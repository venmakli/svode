//! Admission and shutdown of an independently served runtime instance.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use serde::{Deserialize, Serialize};
use svode_agents::identity::SessionKey;
use svode_core::routines::boot_witness::RoutineBootScope;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use svode_core::routines::{
    automatic_admission::AutomaticAdmission,
    boot_witness::RoutinePhysicalBootBinding,
    model::{
        RoutineExecutionAgent, RoutineExecutionTrigger, RoutineManualRequest,
        RoutineOwnerDescriptor, RoutineRunAdmission, RoutineRunInitiator,
    },
    operational::{
        NewAdmittedRoutineRun, QueuedRoutineEvent,
        clearance_pending::{OtherRetainedRoutineWork, OtherRoutineMarker, RoutineClearanceSource},
    },
    store_state::DatabaseIncarnation,
};
use tokio::sync::watch;
use uuid::Uuid;

use crate::agent_sessions::operations_host::AcceptedExclusiveTurn;
use crate::channel::{RequestAddress, ResolvedAddress};
use crate::error::AppError;
use crate::identity::ProjectAddress;
use crate::local::ProjectLease;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::project_runtime::{
    CurrentRoutineExecutionCustody, PreparedLocalMcpClaim, ProjectRuntime,
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::project_sessions::{LocalMcpAdmission, PreparedLocalMcpRequest, ProtectedSessionError};
use crate::registry::{
    ChannelReply, Invocation, OperationMembership, decode_parameters, encode_result,
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::routine_execution::boot_witness::VerifiedNeverStartedRoutine;
use crate::routine_execution::boot_witness::{RoutinePromptProducer, VerifiedRoutineScopeRelease};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::routine_execution::property_action::VerifiedPropertyRoutineClearance;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::terminal::AcceptedTerminalPublication;
use crate::{Capability, ChannelCapability, Kind, RuntimeError, Scope};

pub mod local_automation;

pub const STATUS_OPERATION: &str = "runtime_lifecycle_status";
pub const STOP_OPERATION: &str = "runtime_lifecycle_stop";
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const LOCAL_MCP_WORK_OPERATION: &str = "local_mcp_request";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeMode {
    OnDemand,
    Permanent,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Supervisor {
    Systemd,
    LaunchdAqua,
    LaunchdBackground,
    TaskScheduler,
    Detached,
    Foreground,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginSurvival {
    Yes,
    No,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BootStart {
    WithoutLogin,
    AfterLogin,
    NotStarted,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostCondition {
    LingerEnabled,
    LingerDisabled,
    LingerUnknown,
    GraphicalSession,
    InteractiveSession,
    BackgroundSession,
    NoUserManager,
    UserManagerUnavailable,
    ForegroundProcess,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerAction {
    EnableLinger,
    CheckLinger,
    KeepGraphicalSession,
    KeepInteractiveSession,
    ConfigureSupervisor,
    ConnectExplicitly,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Guarantees {
    pub mode: RuntimeMode,
    pub supervisor: Supervisor,
    pub last_logout: LoginSurvival,
    pub boot_start: BootStart,
    pub condition: HostCondition,
    pub action: OwnerAction,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Work {
    Operation {
        operation: String,
        address: RequestAddress,
    },
    AgentTurn {
        agent: String,
        session: Option<SessionKey>,
        cwd: PathBuf,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ActiveWork {
    pub id: u64,
    #[serde(flatten)]
    pub work: Work,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleStatus {
    pub instance_id: Uuid,
    pub guarantees: Guarantees,
    pub stopping: bool,
    pub work: Vec<ActiveWork>,
    /// Confirms exactly this instance and interruptible work inventory.
    pub confirmation: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum StopOutcome {
    NeedsConfirmation { status: LifecycleStatus },
    Stopping,
}

#[derive(Default)]
struct State {
    local_automation_clients: usize,
    work_revision: u64,
    next_work_id: u64,
    work: BTreeMap<u64, WorkEntry>,
    work_projects: HashMap<u64, ProjectAddress>,
    observations: BTreeMap<u64, (ProjectAddress, Work)>,
    maintenance: BTreeMap<u64, (ProjectAddress, Work)>,
    retiring: HashMap<ProjectAddress, PathBuf>,
    retired: HashSet<ProjectAddress>,
    stopping: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
enum LocalMcpSource {
    Data(Arc<PreparedLocalMcpRequest>),
    SpaceCreation(Arc<PreparedLocalMcpClaim>),
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl LocalMcpSource {
    fn protects_retirement(&self, path: &Path) -> bool {
        match self {
            Self::Data(request) => request.protects_retirement(path),
            Self::SpaceCreation(claim) => claim.protects_retirement(path),
        }
    }
}

struct WorkEntry {
    work: Work,
    protection: Option<RetainedRoutineWork>,
    // The one actual accepted exclusive ordinary producer's immutable
    // weak evidence. It retains no WorkLease, claim, connection or task.
    exclusive_turn: Option<AcceptedExclusiveTurn>,
    // The same accepted scoped producer on its original protected Work.
    // Cloning its observation retains no claim, process or scope hold.
    routine_prompt: Option<RoutinePromptProducer>,
    // The one original current execution with its Git settlement state.
    // Attached only with successful actual scoped publication. It has no
    // WorkLease/strong Lifecycle link, and snapshots never clone this hold.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    routine_custody: Option<Arc<tokio::sync::Mutex<CurrentRoutineExecutionCustody>>>,
    // Positively observed native direct command on the original terminal
    // Operation. No new Work, claim, process or status authority.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    terminal_capture: Option<AcceptedTerminalPublication>,
    // One actual ordinary Operation, with a private source hold. In
    // particular an unregistered target is never serialized as an address.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    local_mcp: Option<LocalMcpSource>,
    // A pre-row marked attempt may be retained with no durable operation
    // row yet. Keep its exact accepted key on this original Work, not in
    // a second replay map. An own no-effect clearance removes the entry.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    manual_operation: Option<CurrentManualOperation>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    automatic_operation: Option<CurrentAutomaticOperation>,
}

/// The exact local Interface operation accepted by the prepared current
/// dispatcher. The wire replay owner remains OperationOutcomes; this
/// binds only a still-retained actual Work before the durable row exists.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(PartialEq, Eq)]
pub(crate) struct CurrentManualOperation {
    pub key: crate::channel::OperationKey,
    pub participant: Uuid,
    pub project: ProjectAddress,
    pub owner: RoutineOwnerDescriptor,
    pub routine_id: String,
    pub request: RoutineManualRequest,
}

/// The existing automatic claim key protects a still-retained pre-row
/// Work from replay, just as a manual operation key does. This is not a
/// second claim store: committed and pending claim outcomes still belong
/// to the actual automatic journal. Schedule observation timestamps and
/// freshly generated run/launch ids are not a second operation identity.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(PartialEq, Eq)]
struct CurrentAutomaticOperation {
    repository_id: String,
    run_key: String,
    project: ProjectAddress,
    owner: RoutineOwnerDescriptor,
    routine_id: String,
    definition_fingerprint: String,
    trigger: RoutineExecutionTrigger,
    executor: RoutineExecutionAgent,
    event: Option<QueuedRoutineEvent>,
}

impl WorkEntry {
    fn ordinary(work: Work) -> Self {
        Self {
            work,
            protection: None,
            exclusive_turn: None,
            routine_prompt: None,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            routine_custody: None,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            terminal_capture: None,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            local_mcp: None,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            manual_operation: None,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            automatic_operation: None,
        }
    }

    fn protects_retirement(&self, path: &Path) -> bool {
        if self
            .protection
            .as_ref()
            .is_some_and(|protection| protection.protects_retirement(path))
        {
            return true;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self
            .local_mcp
            .as_ref()
            .is_some_and(|request| request.protects_retirement(path))
        {
            return true;
        }
        false
    }
}

/// The existing work entry retains the original claim and exact prepared
/// scope. Neither this entry nor its token can own a WorkLease back-reference.
struct RetainedRoutineWork {
    generation: Arc<()>,
    claim: ProjectLease,
    project_root: PathBuf,
    intent: RetainedRoutineIntent,
    actionable: bool,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    marker_stage: RoutineMarkerStage,
}

/// BeforeAttempt is a positive local observation: the owner has not yet
/// crossed the same namespace transaction into a marker write. A dropped
/// or failed marker attempt cannot turn back into this stage.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Clone, PartialEq, Eq)]
enum RoutineMarkerStage {
    Unmarked,
    BeforeAttempt(Uuid),
    Attempted {
        intent: Uuid,
        physical: RoutinePhysicalBootBinding,
        database: DatabaseIncarnation,
    },
}

#[derive(Clone, PartialEq, Eq)]
enum RetainedRoutineIntent {
    Agent {
        scope: RoutineBootScope,
        scope_id: Uuid,
    },
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    Property(Box<PropertyRoutineIntent>),
}

impl RetainedRoutineIntent {
    fn matches_agent(&self, scope: &RoutineBootScope, scope_id: Uuid) -> bool {
        matches!(self, Self::Agent { scope: actual, scope_id: id } if actual == scope && *id == scope_id)
    }
}

/// Distinct no-process identity of one exact property action. It is bound
/// to the original ordinary addressed operation, marker and claim generation.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PropertyRoutineIntent {
    pub(crate) intent_id: Uuid,
    pub(crate) routine_id: String,
    pub(crate) run_id: String,
    pub(crate) admission: RoutineRunAdmission,
}

impl RetainedRoutineWork {
    fn protects_retirement(&self, path: &Path) -> bool {
        self.project_root.starts_with(path) || self.claim.validate(path).is_ok()
    }
}

impl State {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn check_manual_operation(
        &self,
        operation: &CurrentManualOperation,
    ) -> Result<(), RuntimeError> {
        if let Some(previous) = self
            .work
            .values()
            .filter_map(|entry| entry.manual_operation.as_ref())
            .find(|previous| {
                previous.key == operation.key && previous.participant == operation.participant
            })
        {
            return Err(if previous == operation {
                RuntimeError::OperationOutcomeUnknown
            } else {
                RuntimeError::OperationKeyMismatch
            });
        }
        Ok(())
    }

    fn check_admission(&self, project: Option<&ProjectAddress>) -> Result<(), RuntimeError> {
        if self.stopping {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        if project.is_some_and(|address| {
            self.retiring.contains_key(address) || self.retired.contains(address)
        }) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }

    fn admit(&mut self, project: Option<&ProjectAddress>) -> Result<u64, RuntimeError> {
        self.check_admission(project)?;
        self.next_work_id += 1;
        Ok(self.next_work_id)
    }

    fn record_work(&mut self, id: u64, project: Option<ProjectAddress>, entry: WorkEntry) {
        self.work_revision += 1;
        if let Some(project) = project {
            self.work_projects.insert(id, project);
        }
        self.work.insert(id, entry);
    }

    fn has_pending_work(&self) -> bool {
        !self.work.is_empty() || !self.observations.is_empty()
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn terminal_work(&self, id: u64) -> Option<&ProjectAddress> {
        let project = self.work_projects.get(&id)?;
        let entry = self.work.get(&id)?;
        let Work::Operation {
            operation,
            address: RequestAddress::Project { project: addressed },
        } = &entry.work
        else {
            return None;
        };
        if self.stopping
            || self.retiring.contains_key(project)
            || self.retired.contains(project)
            || entry.protection.is_some()
            || operation != "terminal"
            || addressed != project
        {
            return None;
        }
        Some(project)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn property_work_is_current(
        &self,
        id: u64,
        expected_project: &ProjectAddress,
        expected_work: &Work,
    ) -> bool {
        self.check_admission(Some(expected_project)).is_ok()
            && self.work_projects.get(&id) == Some(expected_project)
            && self.work.get(&id).is_some_and(|entry| {
                entry.work == *expected_work
                    && entry.protection.is_none()
                    && entry.exclusive_turn.is_none()
            })
    }

    // Only a current accepted agent-turn record is a candidate: readback,
    // maintenance, operations and terminal-only protection are not.
    fn agent_work(&self, id: u64) -> Option<(&ProjectAddress, &Work)> {
        let project = self.work_projects.get(&id)?;
        let entry = self.work.get(&id)?;
        if entry.protection.as_ref().is_some_and(|p| !p.actionable) {
            return None;
        }
        let work = &entry.work;
        let Work::AgentTurn {
            agent,
            session,
            cwd,
        } = work
        else {
            return None;
        };
        if self.stopping
            || self.retiring.contains_key(project)
            || self.retired.contains(project)
            || agent.trim().is_empty()
            || !cwd.is_absolute()
            || session
                .as_ref()
                .is_some_and(|key| key.agent != *agent || key.session_id.is_empty())
        {
            return None;
        }
        Some((project, work))
    }
}

/// One fence for admitted operations, accepted work and runtime teardown.
#[derive(Clone)]
pub struct Lifecycle(Arc<Inner>);

/// Weak identity of the existing host's actual Lifecycle owner. An Agent
/// listener can sample publications at accept without keeping that owner
/// (or its Work inventory) alive for an accepted stream.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) struct AgentLifecycleWitness(Weak<Inner>);

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl AgentLifecycleWitness {
    pub(crate) fn same_owner(&self, owner: &Lifecycle) -> bool {
        self.0.ptr_eq(&Arc::downgrade(&owner.0))
    }

    #[cfg(windows)]
    pub(crate) fn is_present(&self) -> bool {
        self.0.strong_count() != 0
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn acceptance_snapshot(&self) -> Option<AgentAcceptancePublications> {
        let lifecycle = self.0.upgrade()?;
        let state = lifecycle.state.lock().ok()?;
        // All producer publications come from one original inventory cut;
        // no native process/source observation or second lock at accept.
        Some(AgentAcceptancePublications {
            ordinary: Lifecycle::exclusive_publications(&state),
            routine: Lifecycle::routine_publications(&state),
            terminal: state
                .work
                .iter()
                .filter(|(id, _)| state.terminal_work(**id).is_some())
                .filter_map(|(_, entry)| entry.terminal_capture.clone())
                .collect(),
        })
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) struct AgentAcceptancePublications {
    pub(crate) ordinary: Vec<AcceptedExclusiveTurn>,
    pub(crate) routine: Vec<RoutinePromptProducer>,
    pub(crate) terminal: Vec<AcceptedTerminalPublication>,
}

struct Inner {
    instance_id: Uuid,
    guarantees: Guarantees,
    state: Mutex<State>,
    shutdown: watch::Sender<bool>,
    observations_drained: watch::Sender<bool>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    startup: Option<Arc<crate::project_runtime::StartupGate>>,
}

impl Lifecycle {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn new(instance_id: Uuid, guarantees: Guarantees) -> Self {
        Self(Arc::new(Inner {
            instance_id,
            guarantees,
            state: Mutex::default(),
            shutdown: watch::Sender::new(false),
            observations_drained: watch::Sender::new(true),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            startup: None,
        }))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn with_startup_gate(
        instance_id: Uuid,
        guarantees: Guarantees,
        startup: Arc<crate::project_runtime::StartupGate>,
    ) -> Self {
        let mut owner = Self::new(instance_id, guarantees);
        Arc::get_mut(&mut owner.0)
            .expect("new lifecycle owner")
            .startup = Some(startup);
        owner
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn has_startup_gate(
        &self,
        startup: &Arc<crate::project_runtime::StartupGate>,
    ) -> bool {
        self.0
            .startup
            .as_ref()
            .is_some_and(|gate| Arc::ptr_eq(gate, startup))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn startup_gate(&self) -> Option<&crate::project_runtime::StartupGate> {
        self.0.startup.as_deref()
    }

    fn startup_blocks_shutdown(&self) -> bool {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(startup) = &self.0.startup {
            return !startup.allows_shutdown();
        }
        false
    }

    /// A neutral current admission check under the existing Lifecycle lock.
    /// It must concern the same StartupGate as the actual project service
    /// and never increments the work counter or grants a WorkLease.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn check_current_routine_admission(
        &self,
        startup: &Arc<crate::project_runtime::StartupGate>,
        project: &ProjectAddress,
        held: Option<&crate::local::HeldRoutineDiscovery<'_>>,
    ) -> Result<(), RuntimeError> {
        let state = self.0.state.lock().unwrap();
        if !self.0.startup.as_ref().is_some_and(|gate| {
            Arc::ptr_eq(gate, startup)
                && match held {
                    Some(cut) => gate.allows_project_at_discovery_cut(project, cut),
                    None => gate.allows_project(project),
                }
        }) {
            return Err(RuntimeError::operation(
                "routine_startup_recovery_fenced",
                (),
            ));
        }
        state.check_admission(Some(project))
    }

    /// Neutral read of the same retained generations as actual marked
    /// admission. No candidate exists to exclude and no Work is created.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn observe_current_routine_protections(
        &self,
        claim: &ProjectLease,
        project_root: &Path,
        source: &RoutineClearanceSource<'_>,
        database: DatabaseIncarnation,
    ) -> Option<ObservedRoutineProtections> {
        let state = self.0.state.lock().ok()?;
        if self.0.instance_id != source.runtime.instance_id
            || self.0.startup.is_none()
            || state
                .check_admission(Some(&ProjectAddress {
                    machine_id: source.runtime.machine_id,
                    project_id: source.project_id.to_owned(),
                }))
                .is_err()
        {
            return None;
        }
        Some(state.observe_routine_protections(claim, project_root, source, database, None))
    }

    /// Only a matching retained original current Work is live authority.
    /// A row with this instance ID but no such Work is an unknown fence.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn has_current_routine_work(
        &self,
        project: &ProjectAddress,
        record: &svode_core::routines::model::RoutineRunRecord,
        claim: &ProjectLease,
    ) -> bool {
        let Some(admission) = &record.admission else {
            return false;
        };
        if record.terminal_status.is_some()
            || admission.runtime.instance_id != self.0.instance_id
            || admission.runtime.machine_id != project.machine_id
            || admission.project_id != project.project_id
        {
            return false;
        }
        let state = self.0.state.lock().unwrap();
        state.work.iter().any(|(id, entry)| {
            state.work_projects.get(id) == Some(project)
                && entry.protection.as_ref().is_some_and(|protection| {
                    protection.actionable
                        && protection
                            .claim
                            .matches_generation(&claim.observe_generation())
                        && match &protection.intent {
                            RetainedRoutineIntent::Agent { scope, scope_id } => {
                                scope.owner == admission.owner
                                    && scope.runtime == admission.runtime
                                    && scope.project_id == admission.project_id
                                    && scope.routine_id == record.routine_id
                                    && scope.routine_run_id == record.routine_run_id
                                    && scope.launch_id == record.launch_id
                                    && Some(*scope_id) == admission.execution_scope_id
                            }
                            RetainedRoutineIntent::Property(intent) => {
                                intent.admission == *admission
                                    && intent.routine_id == record.routine_id
                                    && intent.run_id == record.routine_run_id
                            }
                        }
                })
        })
    }

    pub fn admit(&self, work: Work) -> Result<WorkLease, RuntimeError> {
        let project = match &work {
            Work::Operation {
                address: RequestAddress::Project { project } | RequestAddress::Space { project, .. },
                ..
            } => Some(project.clone()),
            _ => None,
        };
        self.admit_in_project(work, project)
    }

    pub fn admit_in_project(
        &self,
        work: Work,
        project: Option<ProjectAddress>,
    ) -> Result<WorkLease, RuntimeError> {
        self.admit_work_entry(WorkEntry::ordinary(work), project, None, None)
    }

    /// Keep the bound operation group for Host admission. HostOrProject
    /// calls addressed to a project still require that project's claim.
    pub(crate) fn admit_channel_work(
        &self,
        work: Work,
        membership: &OperationMembership,
    ) -> Result<WorkLease, RuntimeError> {
        if matches!(
            &work,
            Work::Operation {
                address: RequestAddress::Host,
                ..
            }
        ) {
            self.admit_work_entry(WorkEntry::ordinary(work), None, None, Some(membership))
        } else {
            self.admit(work)
        }
    }

    /// Check the existing Work's exact original request when the durable
    /// lookup has no row yet. The atomic admission repeats the same check.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn check_current_manual_operation(
        &self,
        operation: &CurrentManualOperation,
    ) -> Result<(), RuntimeError> {
        self.0
            .state
            .lock()
            .unwrap()
            .check_manual_operation(operation)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn admit_current_manual_work(
        &self,
        work: Work,
        operation: CurrentManualOperation,
    ) -> Result<WorkLease, RuntimeError> {
        if operation.key.instance_id != self.0.instance_id
            || operation.key.key.is_nil()
            || operation.participant.is_nil()
            || !matches!(&work, Work::AgentTurn { session: None, .. })
        {
            return Err(RuntimeError::AddressDenied);
        }
        let project = operation.project.clone();
        let mut entry = WorkEntry::ordinary(work);
        entry.manual_operation = Some(operation);
        self.admit_work_entry(entry, Some(project), None, None)
    }

    /// Accept one exact current automatic intent into the same Work map.
    /// The accepting dispatcher has already selected the real source;
    /// this is an in-process replay guard, not the admission permit.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn admit_current_automatic_work(
        &self,
        work: Work,
        project: &ProjectAddress,
        intent: &AutomaticAdmission,
        service_approved: &(dyn Fn() -> bool + Sync),
    ) -> Result<WorkLease, RuntimeError> {
        let run = intent.run().map_err(|_| RuntimeError::AddressDenied)?;
        let admission = run.admission;
        let action_matches = match (&work, &admission.executor) {
            (
                Work::AgentTurn {
                    agent,
                    session: None,
                    ..
                },
                RoutineExecutionAgent::Agent {
                    agent: Some(selected),
                    ..
                },
            ) => agent == selected,
            (
                Work::Operation {
                    address:
                        RequestAddress::Project { project: actual }
                        | RequestAddress::Space {
                            project: actual, ..
                        },
                    ..
                },
                RoutineExecutionAgent::Runtime,
            ) => actual == project,
            _ => false,
        };
        if !action_matches
            || admission.project_id != project.project_id
            || admission.runtime.machine_id != project.machine_id
            || admission.runtime.instance_id != self.0.instance_id
            || !matches!(admission.initiator, RoutineRunInitiator::Automatic { participant_id } if !participant_id.is_nil())
            || matches!(admission.trigger, RoutineExecutionTrigger::Manual)
        {
            return Err(RuntimeError::AddressDenied);
        }
        let operation = CurrentAutomaticOperation {
            repository_id: intent.repository_id().into(),
            run_key: intent.run_key().into(),
            project: project.clone(),
            owner: admission.owner.clone(),
            routine_id: run.routine_id.into(),
            definition_fingerprint: run.definition_fingerprint.into(),
            trigger: admission.trigger.clone(),
            executor: admission.executor.clone(),
            event: intent.selected_event().cloned(),
        };
        let mut entry = WorkEntry::ordinary(work);
        entry.automatic_operation = Some(operation);
        self.admit_work_entry(entry, Some(project.clone()), Some(service_approved), None)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn check_automatic_project(
        &self,
        project: &ProjectAddress,
        service_approved: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RuntimeError> {
        let service = self.0.guarantees.mode == RuntimeMode::Permanent && service_approved();
        let state = self.0.state.lock().unwrap();
        self.automatic_project_allowed(&state, service)?;
        state.check_admission(Some(project))
    }

    fn automatic_project_allowed(
        &self,
        state: &State,
        service_approved: bool,
    ) -> Result<(), RuntimeError> {
        if state.local_automation_clients != 0 || service_approved {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeUnavailable)
        }
    }

    fn admit_work_entry(
        &self,
        entry: WorkEntry,
        project: Option<ProjectAddress>,
        automatic_service_approval: Option<&(dyn Fn() -> bool + Sync)>,
        membership: Option<&OperationMembership>,
    ) -> Result<WorkLease, RuntimeError> {
        let automatic_service = automatic_service_approval
            .map(|approved| self.0.guarantees.mode == RuntimeMode::Permanent && approved());
        let mut state = self.0.state.lock().unwrap();
        if let Some(approved) = automatic_service {
            self.automatic_project_allowed(&state, approved)?;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(operation) = &entry.manual_operation {
            state.check_manual_operation(operation)?;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(operation) = &entry.automatic_operation
            && let Some(previous) = state
                .work
                .values()
                .filter_map(|entry| entry.automatic_operation.as_ref())
                .find(|previous| {
                    previous.repository_id == operation.repository_id
                        && previous.run_key == operation.run_key
                })
        {
            return Err(if previous == operation {
                RuntimeError::OperationOutcomeUnknown
            } else {
                RuntimeError::OperationKeyMismatch
            });
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self
            .0
            .startup
            .as_ref()
            .is_some_and(|gate| !gate.allows_work(&entry.work, project.as_ref(), membership))
        {
            return Err(RuntimeError::operation(
                "routine_startup_recovery_fenced",
                (),
            ));
        }
        let id = state.admit(project.as_ref())?;
        state.record_work(id, project, entry);
        Ok(WorkLease {
            owner: self.clone(),
            id,
        })
    }

    /// Private typed admission from the exact current protected short
    /// entry. The map and owner-root lifecycle gate are already held; the
    /// live startup/physical/source check is repeated under this same
    /// Lifecycle lock, where Stop and retirement compete with admission.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn admit_local_mcp_work(
        &self,
        admission: &LocalMcpAdmission<'_>,
    ) -> Result<WorkLease, ProtectedSessionError> {
        let fenced = || {
            ProtectedSessionError::Work(RuntimeError::operation(
                "routine_startup_recovery_fenced",
                (),
            ))
        };
        let mut state = self.0.state.lock().unwrap();
        let startup = self
            .0
            .startup
            .as_ref()
            .filter(|gate| admission.matches_gate(gate))
            .ok_or_else(fenced)?;
        let project = admission.recheck()?;
        self.record_local_mcp_work(
            &mut state,
            startup,
            project,
            LocalMcpSource::Data(admission.request().clone()),
        )
    }

    /// Space creation must drain the short cache, so hold just its original
    /// physical claim under the same Stop and retirement fence.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub fn admit_local_mcp_space_creation(
        &self,
        runtime: &ProjectRuntime,
        claim: Arc<PreparedLocalMcpClaim>,
    ) -> Result<WorkLease, ProtectedSessionError> {
        let mut state = self.0.state.lock().unwrap();
        let startup = self
            .0
            .startup
            .as_ref()
            .filter(|gate| runtime.is_exact_startup_gate(gate))
            .ok_or(ProtectedSessionError::Unavailable)?;
        runtime.recheck_local_mcp_claim(&claim)?;
        if svode_core::system_path::user_facing_path(claim.owner_project())
            != claim.target().project_path
        {
            return Err(ProtectedSessionError::Work(RuntimeError::AddressDenied));
        }
        let project = claim.registered_address()?;
        if project.is_none() != claim.is_ephemeral() {
            return Err(ProtectedSessionError::Unavailable);
        }
        self.record_local_mcp_work(
            &mut state,
            startup,
            project,
            LocalMcpSource::SpaceCreation(claim),
        )
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn record_local_mcp_work(
        &self,
        state: &mut State,
        startup: &crate::project_runtime::StartupGate,
        project: Option<ProjectAddress>,
        source: LocalMcpSource,
    ) -> Result<WorkLease, ProtectedSessionError> {
        let work = Work::Operation {
            operation: match source {
                LocalMcpSource::Data(_) => LOCAL_MCP_WORK_OPERATION,
                LocalMcpSource::SpaceCreation(_) => "create_space",
            }
            .into(),
            // The unregistered case is solely a redacted status projection,
            // not an address accepted by generic Host admission.
            address: project.as_ref().map_or(RequestAddress::Host, |project| {
                RequestAddress::Project {
                    project: project.clone(),
                }
            }),
        };
        if project.is_some() && !startup.allows_work(&work, project.as_ref(), None) {
            return Err(ProtectedSessionError::Work(RuntimeError::operation(
                "routine_startup_recovery_fenced",
                (),
            )));
        }
        if state
            .retiring
            .values()
            .any(|path| source.protects_retirement(path))
        {
            return Err(ProtectedSessionError::Work(RuntimeError::AddressDenied));
        }
        let id = state
            .admit(project.as_ref())
            .map_err(ProtectedSessionError::Work)?;
        let mut entry = WorkEntry::ordinary(work);
        entry.local_mcp = Some(source);
        state.record_work(id, project, entry);
        Ok(WorkLease {
            owner: self.clone(),
            id,
        })
    }

    /// Observe this exact held ordinary Work, not a new admission and not
    /// an outcome. Confirmation of Stop leaves its actual task responsible
    /// for releasing it; a matching public operation/ID is insufficient.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn matches_local_mcp_work(
        &self,
        lease: &WorkLease,
        request: &Arc<PreparedLocalMcpRequest>,
    ) -> bool {
        if !Arc::ptr_eq(&self.0, &lease.owner.0) {
            return false;
        }
        let Ok(project) = request.claim().registered_address() else {
            return false;
        };
        let state = self.0.state.lock().unwrap();
        state.work_projects.get(&lease.id) == project.as_ref()
            && state.work.get(&lease.id).is_some_and(|entry| {
                entry.protection.is_none()
                    && matches!(&entry.local_mcp, Some(LocalMcpSource::Data(actual)) if Arc::ptr_eq(actual, request))
                    && matches!(&entry.work,
                        Work::Operation { operation, address } if operation == LOCAL_MCP_WORK_OPERATION &&
                            match (address, &project) {
                                (RequestAddress::Host, None) => true,
                                (RequestAddress::Project { project: actual }, Some(expected)) => actual == expected,
                                _ => false,
                            })
            })
    }

    /// Observe an existing accepted work lease; do not derive a claim
    /// from the public lifecycle inventory or acquire another work hold.
    pub(crate) fn observe_agent_work(&self, lease: &WorkLease) -> Option<AgentWorkWitness> {
        if !Arc::ptr_eq(&self.0, &lease.owner.0) {
            return None;
        }
        let state = self.0.state.lock().ok()?;
        let (project, work) = state.agent_work(lease.id)?;
        Some(AgentWorkWitness {
            lifecycle: Arc::downgrade(&self.0),
            instance_id: self.0.instance_id,
            id: lease.id,
            project: project.clone(),
            work: work.clone(),
        })
    }

    pub(crate) fn matches_agent_work(&self, witness: &AgentWorkWitness) -> bool {
        if !self.matches_work_owner(witness) {
            return false;
        }
        self.0.state.lock().ok().is_some_and(|state| {
            state.agent_work(witness.id) == Some((&witness.project, &witness.work))
        })
    }

    /// Snapshot the actual ordinary exclusive publications, never a
    /// catalogue lookup or a caller-supplied Work identity. Even an
    /// accepted turn with unknown native evidence is represented. This
    /// does not prove current turn/root/physical source or grant authority.
    /// Revalidate each observation outside the lifecycle lock.
    pub fn accepted_exclusive_turns(&self) -> Vec<AcceptedExclusiveTurn> {
        self.exclusive_publication_snapshot().unwrap_or_default()
    }

    /// Weak observations on the original actionable scoped Routine Work.
    /// The retained execution fence is not a publication after it is
    /// deactivated. Always recheck the exact current turn/source/row
    /// outside this lock; inventory alone grants no caller authority.
    pub fn accepted_routine_prompts(&self) -> Vec<RoutinePromptProducer> {
        let Ok(state) = self.0.state.lock() else {
            return Vec::new();
        };
        Self::routine_publications(&state)
    }

    fn routine_publications(state: &State) -> Vec<RoutinePromptProducer> {
        state
            .work
            .iter()
            .filter(|(id, _)| state.agent_work(**id).is_some())
            .filter_map(|(_, entry)| entry.routine_prompt.clone())
            .collect()
    }

    /// Resolve only the original current publication of this actual
    /// accepting Work/protection generation. Native/row/source validation
    /// will run after State is released, on the exact execution allocation
    /// and physical claim retained here (never on an execution rebuilt by ID).
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn current_routine_custody(
        &self,
        publication: &RoutinePromptProducer,
    ) -> Option<(
        Arc<tokio::sync::Mutex<CurrentRoutineExecutionCustody>>,
        ProjectLease,
    )> {
        let state = self.0.state.lock().ok()?;
        state.agent_work(publication.work_id())?;
        Self::match_routine_custody(&state, publication)
    }

    /// Receipt settlement alone may find the original protected entry after
    /// its task and WorkLease are gone. This is not a live producer lookup
    /// and never reactivates the Work or supplies new dispatch authority.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn retained_routine_custody(
        &self,
        publication: &RoutinePromptProducer,
    ) -> Option<(
        Arc<tokio::sync::Mutex<CurrentRoutineExecutionCustody>>,
        ProjectLease,
    )> {
        let state = self.0.state.lock().ok()?;
        Self::match_routine_custody(&state, publication)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn match_routine_custody(
        state: &State,
        publication: &RoutinePromptProducer,
    ) -> Option<(
        Arc<tokio::sync::Mutex<CurrentRoutineExecutionCustody>>,
        ProjectLease,
    )> {
        let entry = state.work.get(&publication.work_id())?;
        let protection = entry.protection.as_ref()?;
        if !entry.routine_prompt.as_ref()?.same_publication(publication)
            || !publication.matches_generation(&RoutineProducerGeneration(Arc::downgrade(
                &protection.generation,
            )))
            || !protection
                .intent
                .matches_agent(publication.scope(), publication.scope_id())
        {
            return None;
        }
        Some((
            entry.routine_custody.as_ref()?.clone(),
            protection.claim.clone(),
        ))
    }

    fn exclusive_publication_snapshot(&self) -> Option<Vec<AcceptedExclusiveTurn>> {
        let state = self.0.state.lock().ok()?;
        Some(Self::exclusive_publications(&state))
    }

    fn exclusive_publications(state: &State) -> Vec<AcceptedExclusiveTurn> {
        state
            .work
            .iter()
            .filter(|(id, _)| state.agent_work(**id).is_some())
            .filter_map(|(_, entry)| entry.exclusive_turn.clone())
            .collect()
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn observe_agent_accepting_owner(
        &self,
        instance_id: Uuid,
    ) -> Option<AgentLifecycleWitness> {
        (self.0.instance_id == instance_id).then(|| AgentLifecycleWitness(Arc::downgrade(&self.0)))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn matches_exclusive_publication(&self, turn: &AcceptedExclusiveTurn) -> bool {
        self.0.state.lock().ok().is_some_and(|state| {
            let id = turn.canonical().work_id();
            state.agent_work(id).is_some()
                && state.work.get(&id).is_some_and(|entry| {
                    entry.protection.is_none()
                        && entry
                            .exclusive_turn
                            .as_ref()
                            .is_some_and(|actual| actual.same_publication(turn))
                })
        })
    }

    fn is_unpublished_ordinary_work(state: &State, witness: &AgentWorkWitness) -> bool {
        state.agent_work(witness.id) == Some((&witness.project, &witness.work))
            && state
                .work
                .get(&witness.id)
                .is_some_and(|entry| entry.protection.is_none() && entry.exclusive_turn.is_none())
    }

    pub(crate) fn matches_unpublished_canonical_agent_work(
        &self,
        witness: &AgentWorkWitness,
    ) -> bool {
        self.matches_work_owner(witness)
            && matches!(
                &witness.work,
                Work::AgentTurn {
                    session: Some(_),
                    ..
                }
            )
            && self
                .0
                .state
                .lock()
                .ok()
                .is_some_and(|state| Self::is_unpublished_ordinary_work(&state, witness))
    }

    /// Publish only to the actual accepted ordinary canonical Work at the
    /// continued prompt's synchronous acceptance callback. A retired Work
    /// cannot obtain evidence, even if the ordinary prompt was accepted.
    pub(crate) fn publish_exclusive_continuation(&self, turn: AcceptedExclusiveTurn) {
        let witness = turn.canonical().work().agent_work_witness();
        if !self.matches_work_owner(witness)
            || !matches!(
                &witness.work,
                Work::AgentTurn {
                    session: Some(_),
                    ..
                }
            )
        {
            return;
        }
        let Ok(mut state) = self.0.state.lock() else {
            return;
        };
        if Self::is_unpublished_ordinary_work(&state, witness) {
            let id = witness.id;
            state
                .work
                .get_mut(&id)
                .expect("validated Work")
                .exclusive_turn = Some(turn);
        }
    }

    /// Exact original terminal Operation Work from its retained lease.
    /// Readback, maintenance, agent and other operations cannot stand in.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn observe_terminal_work(&self, lease: &WorkLease) -> Option<TerminalWorkWitness> {
        if !Arc::ptr_eq(&self.0, &lease.owner.0) {
            return None;
        }
        let state = self.0.state.lock().ok()?;
        let project = state.terminal_work(lease.id)?;
        Some(TerminalWorkWitness {
            lifecycle: Arc::downgrade(&self.0),
            instance_id: self.0.instance_id,
            id: lease.id,
            project: project.clone(),
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn matches_terminal_work(
        &self,
        lease: &WorkLease,
        witness: &TerminalWorkWitness,
    ) -> bool {
        Arc::ptr_eq(&self.0, &lease.owner.0)
            && self.matches_terminal_owner(witness)
            && witness.id == lease.id
            && self
                .0
                .state
                .lock()
                .ok()
                .is_some_and(|state| state.terminal_work(lease.id) == Some(&witness.project))
    }

    /// Attach the positively sampled direct command only to the same
    /// original accepted terminal Operation. The host has already done
    /// native/source checks outside this lock. A later sample or a stale
    /// Work cannot replace this one original publication.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn publish_terminal_capture(&self, publication: AcceptedTerminalPublication) {
        let work = publication.work();
        if !self.matches_terminal_owner(work) {
            return;
        }
        let Ok(mut state) = self.0.state.lock() else {
            return;
        };
        let id = work.id;
        if state.terminal_work(id) != Some(&work.project) {
            return;
        }
        let Some(entry) = state.work.get_mut(&id) else {
            return;
        };
        if entry.terminal_capture.is_none() {
            entry.terminal_capture = Some(publication);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn matches_terminal_publication(
        &self,
        publication: &AcceptedTerminalPublication,
    ) -> bool {
        let work = publication.work();
        self.matches_terminal_owner(work)
            && self.0.state.lock().ok().is_some_and(|state| {
                state.terminal_work(work.id) == Some(&work.project)
                    && state.work.get(&work.id).is_some_and(|entry| {
                        entry
                            .terminal_capture
                            .as_ref()
                            .is_some_and(|original| original.same_publication(publication))
                    })
            })
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn matches_terminal_owner(&self, work: &TerminalWorkWitness) -> bool {
        work.lifecycle.ptr_eq(&Arc::downgrade(&self.0)) && work.instance_id == self.0.instance_id
    }

    /// Regular selected chat starts cannot become the producer of a
    /// Routine's separately protected execution scope.
    pub(crate) fn matches_provisional_agent_work(&self, witness: &AgentWorkWitness) -> bool {
        self.matches_work_owner(witness)
            && self
                .0
                .state
                .lock()
                .ok()
                .is_some_and(|state| Self::is_provisional(&state, witness))
    }

    fn matches_work_owner(&self, witness: &AgentWorkWitness) -> bool {
        witness.lifecycle.ptr_eq(&Arc::downgrade(&self.0))
            && witness.instance_id == self.0.instance_id
    }

    fn is_provisional(state: &State, witness: &AgentWorkWitness) -> bool {
        matches!(&witness.work, Work::AgentTurn { session: None, .. })
            && Self::is_unpublished_ordinary_work(state, witness)
    }

    /// Promote the single actual accepted Work under its existing lock.
    /// The selected draft must be consumed in this same synchronous
    /// boundary; a retired draft or stopped Work cannot mint a canonical
    /// generation. The callback is only the agent owner's atomic selection
    /// commit, and must not re-enter either owner.
    pub(crate) fn promote_provisional_agent_work(
        &self,
        mut witness: AgentWorkWitness,
        session: &SessionKey,
        consume: impl FnOnce() -> bool,
        accepted: impl FnOnce(AgentWorkWitness) -> Option<AcceptedExclusiveTurn>,
    ) -> Result<bool, RuntimeError> {
        if !self.matches_work_owner(&witness) {
            return Err(RuntimeError::AddressDenied);
        }
        let mut state = self
            .0
            .state
            .lock()
            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
        if !Self::is_provisional(&state, &witness)
            || !matches!(&witness.work, Work::AgentTurn { agent, .. }
                if agent == &session.agent && !session.session_id.is_empty())
        {
            return Err(RuntimeError::AddressDenied);
        }
        if !consume() {
            return Ok(false);
        }
        let Work::AgentTurn {
            session: promoted, ..
        } = &mut state
            .work
            .get_mut(&witness.id)
            .expect("validated Work")
            .work
        else {
            unreachable!()
        };
        *promoted = Some(session.clone());
        let entry = state.work.get_mut(&witness.id).expect("validated Work");
        witness.work = entry.work.clone();
        entry.exclusive_turn = accepted(witness);
        state.work_revision += 1; // A pre-promotion Stop confirmation is stale.
        Ok(true)
    }

    /// Retain precisely the actual accepted work before releasing any
    /// prepared process effect. The caller has already verified the host,
    /// physical source, original claim and exact admitted row/scope intent.
    pub(crate) fn protect_routine_work(
        &self,
        work: &WorkLease,
        expected_project: &ProjectAddress,
        expected_work: &Work,
        claim: &ProjectLease,
        project_root: &Path,
        scope: &RoutineBootScope,
        scope_id: Uuid,
    ) -> Option<RoutineWorkProtection> {
        self.protect_routine_agent_work(
            work,
            expected_project,
            expected_work,
            claim,
            project_root,
            scope,
            scope_id,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            RoutineMarkerStage::Unmarked,
        )
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn protect_marked_routine_work(
        &self,
        work: &WorkLease,
        expected_project: &ProjectAddress,
        expected_work: &Work,
        claim: &ProjectLease,
        project_root: &Path,
        scope: &RoutineBootScope,
        scope_id: Uuid,
        intent_id: Uuid,
    ) -> Option<RoutineWorkProtection> {
        if intent_id.is_nil() {
            return None;
        }
        self.protect_routine_agent_work(
            work,
            expected_project,
            expected_work,
            claim,
            project_root,
            scope,
            scope_id,
            RoutineMarkerStage::BeforeAttempt(intent_id),
        )
    }

    fn protect_routine_agent_work(
        &self,
        work: &WorkLease,
        expected_project: &ProjectAddress,
        expected_work: &Work,
        claim: &ProjectLease,
        project_root: &Path,
        scope: &RoutineBootScope,
        scope_id: Uuid,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        marker_stage: RoutineMarkerStage,
    ) -> Option<RoutineWorkProtection> {
        if self.0.instance_id != scope.runtime.instance_id
            || expected_project.machine_id != scope.runtime.machine_id
            || expected_project.project_id != scope.project_id
            || scope_id.is_nil()
        {
            return None;
        }
        self.protect_routine_intent(
            work,
            expected_project,
            expected_work,
            claim,
            project_root,
            RetainedRoutineIntent::Agent {
                scope: scope.clone(),
                scope_id,
            },
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            marker_stage,
        )
    }

    /// Before any fresh remote claim identity preparation, the property
    /// owner must already possess its exact ordinary addressed Work. The
    /// same predicate is then rechecked atomically when protection binds.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn matches_provisional_property_work(
        &self,
        work: &WorkLease,
        project: &ProjectAddress,
        expected: &Work,
    ) -> bool {
        Arc::ptr_eq(&self.0, &work.owner.0)
            && self
                .0
                .state
                .lock()
                .ok()
                .is_some_and(|state| state.property_work_is_current(work.id, project, expected))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn protect_property_routine_work(
        &self,
        work: &WorkLease,
        expected_project: &ProjectAddress,
        expected_work: &Work,
        claim: &ProjectLease,
        project_root: &Path,
        intent: &PropertyRoutineIntent,
    ) -> Option<RoutineWorkProtection> {
        if self.0.instance_id != intent.admission.runtime.instance_id
            || expected_project.machine_id != intent.admission.runtime.machine_id
            || expected_project.project_id != intent.admission.project_id
            || intent.intent_id.is_nil()
            || !intent
                .admission
                .property_owner_boot_witness
                .as_ref()
                .is_some_and(|witness| witness.matches_intent(intent.intent_id))
            || !matches!(expected_work, Work::Operation { operation, address: RequestAddress::Space { project, space_id } }
                if operation == crate::routine_execution::property_action::PROPERTY_ACTION_WORK_OPERATION
                    && project == expected_project
                    && space_id.as_deref().unwrap_or("root") == intent.admission.owner.space_id)
        {
            return None;
        }
        self.protect_routine_intent(
            work,
            expected_project,
            expected_work,
            claim,
            project_root,
            RetainedRoutineIntent::Property(Box::new(intent.clone())),
            RoutineMarkerStage::BeforeAttempt(intent.intent_id),
        )
    }

    fn protect_routine_intent(
        &self,
        work: &WorkLease,
        expected_project: &ProjectAddress,
        expected_work: &Work,
        claim: &ProjectLease,
        project_root: &Path,
        intent: RetainedRoutineIntent,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        marker_stage: RoutineMarkerStage,
    ) -> Option<RoutineWorkProtection> {
        if !Arc::ptr_eq(&self.0, &work.owner.0) || claim.validate(project_root).is_err() {
            return None;
        }
        let mut state = self.0.state.lock().ok()?;
        let current = match &intent {
            RetainedRoutineIntent::Agent { .. } => {
                state.agent_work(work.id) == Some((expected_project, expected_work))
            }
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            RetainedRoutineIntent::Property(_) => {
                state.property_work_is_current(work.id, expected_project, expected_work)
            }
        };
        if !current {
            return None;
        }
        if state
            .retiring
            .values()
            .any(|retiring| project_root.starts_with(retiring) || claim.validate(retiring).is_ok())
        {
            return None;
        }
        let entry = state.work.get_mut(&work.id)?;
        if entry.protection.is_some() || entry.exclusive_turn.is_some() {
            return None;
        }
        let generation = Arc::new(());
        let token = RoutineWorkProtection {
            owner: Arc::downgrade(&self.0),
            work_id: work.id,
            generation: Arc::downgrade(&generation),
        };
        entry.protection = Some(RetainedRoutineWork {
            generation,
            claim: claim.clone(),
            project_root: project_root.to_path_buf(),
            intent,
            actionable: true,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            marker_stage,
        });
        // Confirmation must not survive a change in interruptibility,
        // even though the visible Work inventory did not change.
        state.work_revision += 1;
        Some(token)
    }

    /// Readback and connection-scoped subscriptions stay under the project
    /// fence (even across disconnect), but interrupt no user work on Stop.
    pub(crate) fn admit_project_observation(
        &self,
        operation: String,
        address: RequestAddress,
    ) -> Result<WorkLease, RuntimeError> {
        let project = match &address {
            RequestAddress::Project { project } | RequestAddress::Space { project, .. } => {
                project.clone()
            }
            RequestAddress::Host => return Err(RuntimeError::AddressDenied),
        };
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self.0.startup.as_ref().is_some_and(|gate| {
            gate.topology_blocks_observation(&project)
                || (crate::project_open::registered_metadata_operation(&operation)
                    && !gate.allows_project(&project))
        }) {
            return Err(RuntimeError::operation(
                "routine_startup_recovery_fenced",
                (),
            ));
        }
        let mut state = self.0.state.lock().unwrap();
        let id = state.admit(Some(&project))?;
        state
            .observations
            .insert(id, (project, Work::Operation { operation, address }));
        self.0.observations_drained.send_replace(false);
        Ok(WorkLease {
            owner: self.clone(),
            id,
        })
    }

    /// Maintenance must not race project retirement, but it is not accepted
    /// user work requiring a separate confirmation to stop the whole runtime.
    /// The normal shutdown owners already drain or close their maintenance.
    pub fn admit_project_maintenance(
        &self,
        project: ProjectAddress,
        operation: &str,
    ) -> Result<WorkLease, RuntimeError> {
        let mut state = self.0.state.lock().unwrap();
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self
            .0
            .startup
            .as_ref()
            .is_some_and(|gate| !gate.allows_project(&project))
        {
            return Err(RuntimeError::operation(
                "routine_startup_recovery_fenced",
                (),
            ));
        }
        let id = state.admit(Some(&project))?;
        let work = Work::Operation {
            operation: operation.to_owned(),
            address: RequestAddress::Project {
                project: project.clone(),
            },
        };
        state.maintenance.insert(id, (project, work));
        Ok(WorkLease {
            owner: self.clone(),
            id,
        })
    }

    pub(crate) fn check_project(&self, address: &RequestAddress) -> Result<(), RuntimeError> {
        let state = self.0.state.lock().unwrap();
        if let RequestAddress::Project { project } | RequestAddress::Space { project, .. } = address
            && (state.retiring.contains_key(project) || state.retired.contains(project))
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }

    /// Atomically fence this exact registration and inspect the work admitted
    /// before the fence. The removal request is added only after the check.
    pub fn begin_project_retirement(
        &self,
        project: ProjectAddress,
        path: &Path,
    ) -> Result<ProjectRetirement, AppError> {
        let physical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let mut state = self.0.state.lock().unwrap();
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self
            .0
            .startup
            .as_ref()
            .is_some_and(|gate| !gate.allows_project(&project) || !gate.allows_path(&physical_path))
        {
            return Err(AppError::PathNotAccessible(project.project_id));
        }
        if state.stopping
            || state.retiring.contains_key(&project)
            || state.retired.contains(&project)
        {
            return Err(AppError::PathNotAccessible(project.project_id));
        }
        let mut work: Vec<_> = state
            .work
            .iter()
            .filter(|(id, entry)| {
                entry.protects_retirement(&physical_path)
                    || state
                    .work_projects
                    .get(id)
                    .map(|owner| owner == &project)
                    .unwrap_or_else(
                        || matches!(&entry.work, Work::AgentTurn { cwd, .. } if cwd.starts_with(path)),
                    )
            })
            .map(|(id, entry)| ActiveWork {
                id: *id,
                work: entry.work.clone(),
            })
            .collect();
        work.extend(
            state
                .maintenance
                .iter()
                .chain(&state.observations)
                .filter(|(_, (owner, _))| owner == &project)
                .map(|(id, (_, work))| ActiveWork {
                    id: *id,
                    work: work.clone(),
                }),
        );
        work.sort_by_key(|item| item.id);
        if !work.is_empty() {
            return Err(AppError::ProjectLiveWork { work });
        }
        state.retiring.insert(project.clone(), physical_path);
        state.work_revision += 1;
        state.next_work_id += 1;
        let id = state.next_work_id;
        state.work.insert(
            id,
            WorkEntry::ordinary(Work::Operation {
                operation: "delete_project".into(),
                address: RequestAddress::Project {
                    project: project.clone(),
                },
            }),
        );
        state.work_projects.insert(id, project.clone());
        Ok(ProjectRetirement {
            owner: self.clone(),
            project,
            id,
            retired: false,
        })
    }

    pub fn status(&self) -> LifecycleStatus {
        self.snapshot(&self.0.state.lock().unwrap())
    }

    fn snapshot(&self, state: &State) -> LifecycleStatus {
        LifecycleStatus {
            instance_id: self.0.instance_id,
            guarantees: self.0.guarantees,
            stopping: state.stopping,
            work: state
                .work
                .iter()
                .map(|(id, entry)| ActiveWork {
                    id: *id,
                    work: entry.work.clone(),
                })
                .collect(),
            confirmation: self.confirmation(state),
        }
    }

    fn confirmation(&self, state: &State) -> String {
        format!("{}/{}", self.0.instance_id, state.work_revision)
    }

    /// Reaping project resources after the last client leaves must also
    /// account for in-flight readback that outlived its channel.
    pub fn has_pending_work(&self) -> bool {
        self.0.state.lock().unwrap().has_pending_work() || self.startup_blocks_shutdown()
    }

    /// Used by idle retirement and by a host draining an idle runtime.
    pub fn stop_if_idle(&self) -> bool {
        let mut state = self.0.state.lock().unwrap();
        if state.stopping || state.has_pending_work() || self.startup_blocks_shutdown() {
            return false;
        }
        state.stopping = true;
        self.0.shutdown.send_replace(true);
        true
    }

    /// Retirement of the active installation uses the same work fence and
    /// exact work inventory as a deliberate stop.
    pub fn stop_for_update(&self, confirmation: Option<&str>) -> bool {
        self.request_stop(confirmation.map(str::to_owned))
            .is_ok_and(|(_, receipt)| receipt.is_some())
    }

    pub async fn until_shutdown(&self) {
        let _ = self.0.shutdown.subscribe().wait_for(|stop| *stop).await;
    }

    /// Channel readback keeps its admission beyond the waiting connection.
    /// Drain it before tearing down project resources, after closing admission.
    pub async fn drain_observations(&self) {
        {
            let mut state = self.0.state.lock().unwrap();
            if self.startup_blocks_shutdown() {
                return;
            }
            state.stopping = true;
        }
        let _ = self
            .0
            .observations_drained
            .subscribe()
            .wait_for(|drained| *drained)
            .await;
    }

    fn request_stop(
        &self,
        confirmation: Option<String>,
    ) -> Result<(StopOutcome, Option<StopReceipt>), RuntimeError> {
        let mut state = self.0.state.lock().unwrap();
        if state.stopping {
            return Ok((StopOutcome::Stopping, None));
        }
        let refused = match confirmation {
            Some(token) => token != self.confirmation(&state),
            None => !state.work.is_empty(),
        };
        if refused {
            return Ok((
                StopOutcome::NeedsConfirmation {
                    status: self.snapshot(&state),
                },
                None,
            ));
        }
        if self.startup_blocks_shutdown() {
            return Err(RuntimeError::operation(
                "routine_startup_recovery_fenced",
                self.snapshot(&state),
            ));
        }
        if state.work.values().any(|entry| entry.protection.is_some()) {
            return Err(RuntimeError::operation(
                "routine_execution_fenced",
                self.snapshot(&state),
            ));
        }

        state.stopping = true;
        Ok((
            StopOutcome::Stopping,
            Some(StopReceipt {
                owner: self.clone(),
            }),
        ))
    }

    pub(crate) fn bind_channel(&self) -> ChannelCapability {
        let lifecycle = self.clone();
        ChannelCapability {
            capability: Capability::Lifecycle,
            select: crate::registry::OperationMembership::Interface(|name| match name {
                STATUS_OPERATION => Some((Scope::Host, Kind::Read)),
                STOP_OPERATION => Some((Scope::Host, Kind::Change)),
                _ => None,
            }),
            dispatch: Box::new(move |name, invocation| {
                let lifecycle = lifecycle.clone();
                let status = name == STATUS_OPERATION;
                Box::pin(async move {
                    let Invocation::Channel {
                        params,
                        address: ResolvedAddress::Host,
                        ..
                    } = invocation
                    else {
                        return Err(RuntimeError::AddressDenied);
                    };
                    if status {
                        decode_parameters::<StatusParameters>(serde_json::Value::Object(params))?;
                        let encoded = encode_result(lifecycle.status(), true).await?;
                        return Ok(ChannelReply {
                            encoded,
                            stop: None,
                        });
                    }
                    let StopParameters { confirmation } =
                        decode_parameters(serde_json::Value::Object(params))?;
                    let (reply, stop) = lifecycle.request_stop(confirmation)?;
                    Ok(ChannelReply {
                        encoded: encode_result(reply, true).await?,
                        stop,
                    })
                })
            }),
            routine_outcome: None,
            authorize_outcome: Box::new(|_| {
                Box::pin(async { Err(RuntimeError::CapabilityUnavailable) })
            }),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusParameters {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopParameters {
    confirmation: Option<String>,
}

/// The retirement fence lasts through the registry/file effect. A successful
/// removal keeps the old address closed even for already resolved requests.
pub struct ProjectRetirement {
    owner: Lifecycle,
    project: ProjectAddress,
    id: u64,
    retired: bool,
}

impl ProjectRetirement {
    pub fn commit(&mut self) {
        self.retired = true;
    }
}

impl Drop for ProjectRetirement {
    fn drop(&mut self) {
        let mut state = self.owner.0.state.lock().unwrap();
        state.retiring.remove(&self.project);
        if self.retired {
            state.retired.insert(self.project.clone());
        }
        let removed = state.work.remove(&self.id);
        state.work_projects.remove(&self.id);
        state.work_revision += 1;
        drop(state);
        drop(removed);
    }
}

/// Non-persistable, non-owning observation of one exact accepted agent
/// work. IDs are unique inside a lifecycle generation, not across hosts.
#[derive(Clone)]
pub(crate) struct AgentWorkWitness {
    lifecycle: Weak<Inner>,
    pub(crate) instance_id: Uuid,
    pub(crate) id: u64,
    pub(crate) project: ProjectAddress,
    pub(crate) work: Work,
}

/// Weak generation of a real terminal Operation Work, not an agent turn.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) struct TerminalWorkWitness {
    lifecycle: Weak<Inner>,
    pub(crate) instance_id: Uuid,
    id: u64,
    pub(crate) project: ProjectAddress,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl TerminalWorkWitness {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

/// Non-owning handle to one retained Work generation. Neither dropping the
/// consumer nor losing this settlement handle authorizes release by id.
#[derive(Clone)]
pub(crate) struct RoutineWorkProtection {
    owner: Weak<Inner>,
    work_id: u64,
    generation: Weak<()>,
}

/// Observation only: unlike the settlement handle, dropping this weak
/// generation does not deactivate the existing producer or release Work.
#[derive(Clone)]
pub(crate) struct RoutineProducerGeneration(Weak<()>);

impl RoutineProducerGeneration {
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

/// An immutable observation of the existing retained entries, not another
/// guard or lease. The same writer recheck compares the exact generations
/// after waiting for BEGIN IMMEDIATE.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) struct ObservedRoutineProtections {
    entries: Vec<ObservedRoutineProtection>,
    unknown: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct ObservedRoutineProtection {
    work_id: u64,
    generation: Weak<()>,
    intent: RetainedRoutineIntent,
    stage: RoutineMarkerStage,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl ObservedRoutineProtections {
    /// A same-run marker must be the one whose exact attempt crossed
    /// this retained generation. An attempted entry with no such marker
    /// remains in the core evidence (never inferred absent or cleared).
    pub(crate) fn observed_marker_attempts_match(
        &self,
        markers: &[OtherRoutineMarker<'_>],
    ) -> bool {
        self.entries.iter().all(|entry| {
            let run_id = match &entry.intent {
                RetainedRoutineIntent::Agent { scope, .. } => scope.routine_run_id.as_str(),
                RetainedRoutineIntent::Property(intent) => intent.run_id.as_str(),
            };
            markers.iter().filter(|marker| marker.identity.run_id == run_id).all(|marker| {
                matches!(&entry.stage, RoutineMarkerStage::Attempted { intent, .. } if *intent == marker.intent_id)
            })
        })
    }

    pub(crate) fn evidence(&self) -> Vec<OtherRetainedRoutineWork<'_>> {
        self.entries
            .iter()
            .map(|entry| match &entry.intent {
                RetainedRoutineIntent::Agent { scope, scope_id } => {
                    OtherRetainedRoutineWork::Agent {
                        scope,
                        scope_id: *scope_id,
                    }
                }
                RetainedRoutineIntent::Property(intent) => OtherRetainedRoutineWork::Property {
                    intent_id: intent.intent_id,
                    routine_id: &intent.routine_id,
                    run_id: &intent.run_id,
                    admission: &intent.admission,
                },
            })
            .collect()
    }

    pub(crate) fn is_unknown(&self) -> bool {
        self.unknown
    }

    pub(crate) fn same_as(&self, other: &Self) -> bool {
        self.unknown == other.unknown
            && self.entries.len() == other.entries.len()
            && self.entries.iter().zip(&other.entries).all(|(a, b)| {
                a.work_id == b.work_id
                    && a.generation.ptr_eq(&b.generation)
                    && a.intent == b.intent
                    && a.stage == b.stage
            })
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl State {
    fn observe_routine_protections(
        &self,
        claim: &ProjectLease,
        project_root: &Path,
        source: &RoutineClearanceSource<'_>,
        database: DatabaseIncarnation,
        excluded_work: Option<u64>,
    ) -> ObservedRoutineProtections {
        let generation = claim.observe_generation();
        let mut result = Vec::new();
        let mut unknown = false;
        for (&id, work) in &self.work {
            let Some(entry) = &work.protection else {
                continue;
            };
            if excluded_work == Some(id) {
                continue;
            }
            let (project, descriptor, routine) = entry.intent.routine_identity();
            if routine != source.routine_id || descriptor.owner_path != source.owner.owner_path {
                continue;
            }
            let same_claim = entry.claim.matches_generation(&generation);
            let same_logical =
                project == source.project_id && descriptor.space_id == source.owner.space_id;
            let same_physical = matches!(&entry.marker_stage, RoutineMarkerStage::Attempted {physical,..} if physical == source.physical);
            if !same_logical
                && !same_physical
                && !(same_claim && descriptor.space_id == source.owner.space_id)
            {
                continue;
            }
            // Relevant mismatched actual protection remains unknown, not
            // a known-empty inventory. Preserve it in the snapshot so the
            // existing ordinary typed refusal can win without no-effect
            // permission, rather than throwing away its arbitration.
            let runtime_matches = match &entry.intent {
                RetainedRoutineIntent::Agent { scope, .. } => scope.runtime == source.runtime,
                RetainedRoutineIntent::Property(intent) => {
                    intent.admission.runtime == source.runtime
                }
            };
            let exact_source = same_claim
                && same_logical
                && descriptor == source.owner
                && runtime_matches
                && entry.project_root == project_root;
            if !exact_source {
                unknown = true;
            } else {
                match &entry.marker_stage {
                    RoutineMarkerStage::BeforeAttempt(_) => {
                        // This exact stage is protected by the outer namespace
                        // transaction, so no marker/row attempt can start.
                        continue;
                    }
                    RoutineMarkerStage::Attempted {
                        physical,
                        database: other_database,
                        ..
                    } if physical != source.physical || *other_database != database => {
                        unknown = true
                    }
                    _ => (),
                }
            }
            result.push(ObservedRoutineProtection {
                work_id: id,
                generation: Arc::downgrade(&entry.generation),
                intent: entry.intent.clone(),
                stage: entry.marker_stage.clone(),
            });
        }
        ObservedRoutineProtections {
            entries: result,
            unknown,
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl RetainedRoutineIntent {
    fn routine_identity(&self) -> (&str, &RoutineOwnerDescriptor, &str) {
        match self {
            Self::Agent { scope, .. } => (&scope.project_id, &scope.owner, &scope.routine_id),
            Self::Property(intent) => (
                &intent.admission.project_id,
                &intent.admission.owner,
                &intent.routine_id,
            ),
        }
    }

    fn matches_marked_run(&self, run: &NewAdmittedRoutineRun<'_>, intent_id: Uuid) -> bool {
        match self {
            Self::Agent { scope, scope_id } => {
                scope.project_id == run.admission.project_id
                    && scope.owner == run.admission.owner
                    && scope.runtime == run.admission.runtime
                    && scope.routine_id == run.routine_id
                    && scope.routine_run_id == run.routine_run_id
                    && Some(scope.launch_id.as_str()) == run.launch_id
                    && run.admission.execution_scope_id == Some(*scope_id)
            }
            Self::Property(intent) => {
                intent.intent_id == intent_id
                    && intent.routine_id == run.routine_id
                    && intent.run_id == run.routine_run_id
                    && intent.admission == *run.admission
            }
        }
    }
}

impl RoutineWorkProtection {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn original_work_id(&self) -> u64 {
        self.work_id
    }

    fn entry<'a>(&self, state: &'a State) -> Option<&'a RetainedRoutineWork> {
        let protection = state.work.get(&self.work_id)?.protection.as_ref()?;
        self.generation
            .ptr_eq(&Arc::downgrade(&protection.generation))
            .then_some(protection)
    }

    /// Called only under the actual LocalOwner namespace transaction,
    /// immediately before attempting the exact marker write.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn begin_marker_attempt(
        &self,
        claim: &ProjectLease,
        run: &NewAdmittedRoutineRun<'_>,
        intent_id: Uuid,
        physical: &RoutinePhysicalBootBinding,
        database: DatabaseIncarnation,
    ) -> bool {
        let Some(owner) = self.owner.upgrade() else {
            return false;
        };
        let Ok(mut state) = owner.state.lock() else {
            return false;
        };
        if state.stopping
            || !self.entry(&state).is_some_and(|entry| {
                entry.claim.matches_generation(&claim.observe_generation())
                    && entry.marker_stage == RoutineMarkerStage::BeforeAttempt(intent_id)
                    && entry.intent.matches_marked_run(run, intent_id)
            })
        {
            return false;
        }
        let entry = state
            .work
            .get_mut(&self.work_id)
            .unwrap()
            .protection
            .as_mut()
            .unwrap();
        entry.marker_stage = RoutineMarkerStage::Attempted {
            intent: intent_id,
            physical: physical.clone(),
            database,
        };
        true
    }

    /// Read the exact other current protection entries from this one
    /// accepting Lifecycle. No second inventory or protection is created.
    /// The actual namespace transaction holds marker-attempt transitions
    /// closed until the writer and its no-effect/clearance check finish.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn observe_other_routine_protections(
        &self,
        claim: &ProjectLease,
        source: &RoutineClearanceSource<'_>,
        database: DatabaseIncarnation,
        run: &NewAdmittedRoutineRun<'_>,
        own_intent: Uuid,
    ) -> Option<ObservedRoutineProtections> {
        let owner = self.owner.upgrade()?;
        let state = owner.state.lock().ok()?;
        let own = self.entry(&state)?;
        let generation = claim.observe_generation();
        if state.stopping
            || !own.claim.matches_generation(&generation)
            || own.marker_stage
                != (RoutineMarkerStage::Attempted {
                    intent: own_intent,
                    physical: source.physical.clone(),
                    database,
                })
            || !own.intent.matches_marked_run(run, own_intent)
        {
            return None;
        }
        Some(state.observe_routine_protections(
            claim,
            &own.project_root,
            source,
            database,
            Some(self.work_id),
        ))
    }

    pub(crate) fn matches(
        &self,
        claim: &ProjectLease,
        scope: &RoutineBootScope,
        scope_id: Uuid,
    ) -> bool {
        self.owner.upgrade().is_some_and(|owner| {
            let Ok(state) = owner.state.lock() else {
                return false;
            };
            !state.stopping
                && self.entry(&state).is_some_and(|entry| {
                    entry.intent.matches_agent(scope, scope_id)
                        && entry.claim.matches_generation(&claim.observe_generation())
                })
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn matches_property(
        &self,
        claim: &ProjectLease,
        intent: &PropertyRoutineIntent,
    ) -> bool {
        self.owner.upgrade().is_some_and(|owner| {
            let Ok(state) = owner.state.lock() else { return false; };
            !state.stopping && self.entry(&state).is_some_and(|entry| {
                entry.actionable && matches!(&entry.intent, RetainedRoutineIntent::Property(actual) if actual.as_ref() == intent)
                    && entry.claim.matches_generation(&claim.observe_generation())
            })
        })
    }

    /// Actionability is strictly narrower than the retained settlement
    /// fence. This checks the exact original accepted Work and protection
    /// generation, without a filesystem operation or another hold.
    pub(crate) fn observe_producer(
        &self,
        work: &AgentWorkWitness,
        claim: &ProjectLease,
        scope: &RoutineBootScope,
        scope_id: Uuid,
    ) -> Option<RoutineProducerGeneration> {
        let owner = self.owner.upgrade()?;
        let state = owner.state.lock().ok()?;
        self.current_producer_work(&owner, &state, work, claim, scope, scope_id)
            .then(|| RoutineProducerGeneration(self.generation.clone()))
    }

    fn current_producer_work(
        &self,
        owner: &Inner,
        state: &State,
        work: &AgentWorkWitness,
        claim: &ProjectLease,
        scope: &RoutineBootScope,
        scope_id: Uuid,
    ) -> bool {
        self.owner.ptr_eq(&work.lifecycle)
            && work.id == self.work_id
            && work.instance_id == owner.instance_id
            && state.agent_work(self.work_id) == Some((&work.project, &work.work))
            && self.entry(state).is_some_and(|protection| {
                protection.intent.matches_agent(scope, scope_id)
                    && protection
                        .claim
                        .matches_generation(&claim.observe_generation())
            })
    }

    /// Publish at the original scoped prompt's commit boundary, after
    /// its fallible observer, with the final exact same Work/protection
    /// check under this lock. No publication on refusal or replacement.
    pub(crate) fn publish_producer(
        &self,
        work: &AgentWorkWitness,
        claim: &ProjectLease,
        producer: RoutinePromptProducer,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))] custody: Option<
            Arc<tokio::sync::Mutex<CurrentRoutineExecutionCustody>>,
        >,
    ) -> bool {
        let Some(owner) = self.owner.upgrade() else {
            return false;
        };
        let Ok(mut state) = owner.state.lock() else {
            return false;
        };
        if producer.work_id() != self.work_id
            || !producer.matches_generation(&RoutineProducerGeneration(self.generation.clone()))
            || !self.current_producer_work(
                &owner,
                &state,
                work,
                claim,
                producer.scope(),
                producer.scope_id(),
            )
        {
            return false;
        }
        let entry = state.work.get_mut(&self.work_id).expect("validated Work");
        if entry.routine_prompt.is_some() {
            return false;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        {
            if entry.routine_custody.is_some() {
                return false;
            }
            entry.routine_custody = custody;
        }
        entry.routine_prompt = Some(producer);
        true
    }

    pub(crate) fn matches_producer_publication(&self, producer: &RoutinePromptProducer) -> bool {
        self.owner.upgrade().is_some_and(|owner| {
            owner.state.lock().ok().is_some_and(|state| {
                self.entry(&state).is_some()
                    && state.agent_work(self.work_id).is_some()
                    && state.work.get(&self.work_id).is_some_and(|entry| {
                        entry
                            .routine_prompt
                            .as_ref()
                            .is_some_and(|original| original.same_publication(producer))
                    })
            })
        })
    }

    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        self.owner.ptr_eq(&other.owner)
            && self.work_id == other.work_id
            && self.generation.ptr_eq(&other.generation)
    }

    /// A retained terminal fence is no longer an actionable agent turn.
    pub(crate) fn deactivate_producer(&self) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let mut state = owner.state.lock().unwrap();
        if self.entry(&state).is_some() {
            state
                .work
                .get_mut(&self.work_id)
                .unwrap()
                .protection
                .as_mut()
                .unwrap()
                .actionable = false;
        }
    }

    /// Only a readback of the exact positive release transaction, tied to
    /// this opaque generation, can remove the retained Work and claim.
    pub(crate) fn release_verified(&self, proof: &VerifiedRoutineScopeRelease<'_>) -> bool {
        if !self.same_generation(proof.protection()) {
            return false;
        }
        self.release_generation(|intent| intent.matches_agent(proof.scope(), proof.scope_id()))
    }

    /// Distinct from a terminal outcome or positive cessation, this is the
    /// same never-started manual intent's definite non-admission and
    /// durable marker clearance. No other retained Work can be released.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn release_never_started(&self, proof: &VerifiedNeverStartedRoutine<'_>) -> bool {
        if !self.same_generation(proof.protection()) {
            return false;
        }
        self.release_generation(|intent| intent.matches_agent(proof.scope(), proof.scope_id()))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn release_property(&self, proof: &VerifiedPropertyRoutineClearance<'_>) -> bool {
        if !self.same_generation(proof.protection()) {
            return false;
        }
        self.release_generation(|intent| matches!(intent, RetainedRoutineIntent::Property(actual) if actual.as_ref() == proof.intent()))
    }

    fn release_generation(&self, matches: impl FnOnce(&RetainedRoutineIntent) -> bool) -> bool {
        let Some(owner) = self.owner.upgrade() else {
            return false;
        };
        let removed = {
            let mut state = owner.state.lock().unwrap();
            if self
                .entry(&state)
                .is_none_or(|entry| !matches(&entry.intent))
            {
                return false;
            }
            state.work_projects.remove(&self.work_id);
            state.work_revision += 1;
            state.work.remove(&self.work_id)
        };
        // The physical claim drops outside the lifecycle lock.
        removed.is_some()
    }
}

impl Drop for RoutineWorkProtection {
    fn drop(&mut self) {
        self.deactivate_producer();
    }
}

/// Keeps admitted work under the lifecycle fence for its lifetime.
pub struct WorkLease {
    owner: Lifecycle,
    id: u64,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl WorkLease {
    /// Receipt-only custody for the actual original task owner, not a
    /// producer lookup: terminal or unknown fences no longer authorize live
    /// agent operations, but retain the same unsettled execution state.
    pub(crate) fn retains_routine_custody(
        &self,
        custody: &Arc<tokio::sync::Mutex<CurrentRoutineExecutionCustody>>,
    ) -> bool {
        self.owner.0.state.lock().ok().is_some_and(|state| {
            state.work.get(&self.id).is_some_and(|entry| {
                entry.protection.is_some()
                    && entry
                        .routine_custody
                        .as_ref()
                        .is_some_and(|held| Arc::ptr_eq(held, custody))
            })
        })
    }
}

impl Drop for WorkLease {
    fn drop(&mut self) {
        let removed = {
            let mut state = self.owner.0.state.lock().unwrap();
            if state.maintenance.remove(&self.id).is_some() {
                return;
            }
            if state.observations.remove(&self.id).is_some() {
                if state.observations.is_empty() {
                    self.owner.0.observations_drained.send_replace(true);
                }
                return;
            }
            if let Some(protection) = state
                .work
                .get_mut(&self.id)
                .and_then(|entry| entry.protection.as_mut())
            {
                protection.actionable = false;
                return;
            }
            let removed = state.work.remove(&self.id);
            if removed.is_some() {
                state.work_projects.remove(&self.id);
                state.work_revision += 1;
            }
            removed
        };
        // In particular the protected local request's session/physical
        // hold may release a closing entry; never drop it under State.
        drop(removed);
    }
}

/// Teardown may begin after the stop reply flushes or its connection closes.
pub(crate) struct StopReceipt {
    owner: Lifecycle,
}

impl Drop for StopReceipt {
    fn drop(&mut self) {
        self.owner.0.shutdown.send_replace(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lifecycle() -> Lifecycle {
        Lifecycle::new(
            Uuid::new_v4(),
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager,
                action: OwnerAction::ConfigureSupervisor,
            },
        )
    }

    fn work() -> Work {
        Work::Operation {
            operation: "start".into(),
            address: RequestAddress::Host,
        }
    }

    #[tokio::test]
    async fn confirmation_covers_exactly_the_work_list_and_closes_admission_before_reply() {
        let owner = lifecycle();
        let one = owner.admit(work()).unwrap();
        let (StopOutcome::NeedsConfirmation { status }, None) = owner.request_stop(None).unwrap()
        else {
            panic!("stop must show the live work");
        };
        assert_eq!(status.work.len(), 1);
        let two = owner.admit(work()).unwrap();
        assert!(!owner.stop_if_idle());
        assert!(matches!(
            owner.request_stop(Some(status.confirmation)).unwrap(),
            (StopOutcome::NeedsConfirmation { .. }, None)
        ));
        let (StopOutcome::Stopping, Some(receipt)) = owner
            .request_stop(Some(owner.status().confirmation))
            .unwrap()
        else {
            panic!("the exact inventory can be confirmed");
        };
        assert!(owner.admit(work()).is_err());
        assert!(!*owner.0.shutdown.borrow());
        drop(receipt);
        owner.until_shutdown().await;
        drop((one, two));
    }

    #[tokio::test]
    async fn retirement_competes_with_admission_under_one_lock() {
        for _ in 0..32 {
            let owner = lifecycle();
            let admitting = owner.clone();
            let lease = tokio::task::spawn_blocking(move || admitting.admit(work()));
            let stopped = owner.stop_for_update(None);
            assert_ne!(stopped, lease.await.unwrap().is_ok());
            if !stopped {
                assert!(owner.stop_if_idle());
            }
        }
    }

    #[test]
    fn an_update_confirmation_cannot_interrupt_newly_admitted_work() {
        let owner = lifecycle();
        let _accepted = owner.admit(work()).unwrap();
        let former = owner.status().confirmation;
        let _new = owner.admit(work()).unwrap();
        assert!(!owner.stop_for_update(Some(&former)));
        assert!(!owner.status().stopping);
        assert!(owner.stop_for_update(Some(&owner.status().confirmation)));
        assert!(owner.admit(work()).is_err());
    }
    #[test]
    fn project_retirement_refuses_only_live_work_of_that_project() {
        let owner = lifecycle();
        let project = ProjectAddress {
            machine_id: Uuid::new_v4(),
            project_id: "target".into(),
        };
        let other = ProjectAddress {
            project_id: "other".into(),
            ..project.clone()
        };
        let target_work = Work::Operation {
            operation: "write_page_body".into(),
            address: RequestAddress::Project {
                project: project.clone(),
            },
        };
        let other_work = Work::Operation {
            operation: "clone".into(),
            address: RequestAddress::Project {
                project: other.clone(),
            },
        };
        let _other = owner.admit(other_work.clone()).unwrap();
        let running = owner.admit(target_work.clone()).unwrap();
        let Err(AppError::ProjectLiveWork { work }) =
            owner.begin_project_retirement(project.clone(), Path::new("/project"))
        else {
            panic!("must list live work");
        };
        assert_eq!(work.len(), 1);
        assert_eq!(work[0].work, target_work);
        let retryable = owner.admit(target_work.clone()).unwrap();
        drop((running, retryable));
        let mut retirement = owner
            .begin_project_retirement(project.clone(), Path::new("/project"))
            .unwrap();
        assert!(owner.admit(target_work.clone()).is_err());
        assert!(owner.admit(other_work).is_ok());
        assert_eq!(owner.status().work.len(), 2);
        retirement.commit();
        drop(retirement);
        assert!(owner.admit(target_work).is_err());
    }

    #[test]
    fn maintenance_fences_project_removal_without_changing_the_stop_contract() {
        let owner = lifecycle();
        let project = ProjectAddress {
            machine_id: Uuid::new_v4(),
            project_id: "target".into(),
        };
        let initial = owner.status().confirmation;
        let maintenance = owner
            .admit_project_maintenance(project.clone(), "background_index")
            .unwrap();
        let status = owner.status();
        assert!(status.work.is_empty());
        assert_eq!(status.confirmation, initial);
        let Err(AppError::ProjectLiveWork { work }) =
            owner.begin_project_retirement(project.clone(), Path::new("/project"))
        else {
            panic!("retirement must account for active maintenance");
        };
        assert_eq!(work.len(), 1);
        assert_eq!(
            work[0].work,
            Work::Operation {
                operation: "background_index".into(),
                address: RequestAddress::Project {
                    project: project.clone(),
                },
            },
        );
        drop(maintenance);
        assert_eq!(owner.status().confirmation, initial);
        let retirement = owner
            .begin_project_retirement(project.clone(), Path::new("/project"))
            .unwrap();
        assert!(
            owner
                .admit_project_maintenance(project.clone(), "background_sync")
                .is_err()
        );
        drop(retirement);
        let _maintenance = owner
            .admit_project_maintenance(project, "background_sync")
            .unwrap();
        assert!(owner.stop_if_idle());
    }

    #[tokio::test]
    async fn observation_is_fenced_and_drained_without_reconfirming_interruptible_work() {
        let owner = lifecycle();
        let project = ProjectAddress {
            machine_id: Uuid::new_v4(),
            project_id: "target".into(),
        };
        let address = RequestAddress::Space {
            project: project.clone(),
            space_id: Some("child".into()),
        };
        let before = owner.status();
        let observation = owner
            .admit_project_observation("read_page".into(), address.clone())
            .unwrap();
        assert!(owner.has_pending_work());
        assert!(!owner.stop_if_idle());
        assert_eq!(owner.status(), before);

        let Err(AppError::ProjectLiveWork {
            work: observed_work,
        }) = owner.begin_project_retirement(project.clone(), Path::new("/project"))
        else {
            panic!("project retirement must also fence observations")
        };
        assert_eq!(observed_work.len(), 1);
        assert_eq!(
            observed_work[0].work,
            Work::Operation {
                operation: "read_page".into(),
                address: address.clone(),
            }
        );

        let other = ProjectAddress {
            project_id: "other".into(),
            ..project
        };
        let mut retiring = owner
            .begin_project_retirement(other.clone(), Path::new("/other"))
            .unwrap();
        let other_address = RequestAddress::Project { project: other };
        assert!(matches!(
            owner.admit_project_observation("read".into(), other_address.clone()),
            Err(RuntimeError::AddressDenied)
        ));
        retiring.commit();
        drop(retiring);
        assert!(matches!(
            owner.admit_project_observation("read".into(), other_address),
            Err(RuntimeError::AddressDenied)
        ));

        let _turn = owner.admit(work()).unwrap();
        let confirmed = owner.status();
        assert_eq!(confirmed.work.len(), 1);
        let newer_observation = owner
            .admit_project_observation("read_page".into(), address.clone())
            .unwrap();
        drop(newer_observation);
        assert_eq!(owner.status(), confirmed);
        assert!(matches!(
            owner.request_stop(Some(confirmed.confirmation)).unwrap(),
            (StopOutcome::Stopping, Some(_))
        ));
        assert!(matches!(
            owner.admit_project_observation("read".into(), address),
            Err(RuntimeError::RuntimeUnavailable)
        ));

        let draining = owner.drain_observations();
        tokio::pin!(draining);
        assert!(futures_util::poll!(&mut draining).is_pending());
        drop(observation);
        draining.await;
    }

    #[tokio::test]
    async fn update_closes_admission_with_readback_but_no_interruptible_work() {
        let owner = lifecycle();
        let address = RequestAddress::Project {
            project: ProjectAddress {
                machine_id: Uuid::new_v4(),
                project_id: "target".into(),
            },
        };
        let observation = owner
            .admit_project_observation("read".into(), address.clone())
            .unwrap();
        assert!(owner.status().work.is_empty());
        assert!(owner.stop_for_update(None));
        owner.until_shutdown().await;
        assert!(matches!(
            owner.admit_project_observation("read".into(), address),
            Err(RuntimeError::RuntimeUnavailable)
        ));
        let draining = owner.drain_observations();
        tokio::pin!(draining);
        assert!(futures_util::poll!(&mut draining).is_pending());
        drop(observation);
        draining.await;
        assert!(!owner.has_pending_work());
    }

    #[test]
    fn confirmation_rejects_a_new_turn_even_when_the_inventory_looks_the_same_again() {
        let owner = lifecycle();
        let _accepted = owner.admit(work()).unwrap();
        let initial = owner.status();
        drop(owner.admit(work()).unwrap());
        let current = owner.status();
        assert_eq!(initial.work, current.work);
        assert!(!owner.stop_for_update(Some(&initial.confirmation)));
        assert!(!owner.stop_for_update(Some(&lifecycle().status().confirmation)));
        let project = ProjectAddress {
            machine_id: Uuid::new_v4(),
            project_id: "target".into(),
        };
        let read = owner
            .admit_project_observation("read".into(), RequestAddress::Project { project })
            .unwrap();
        assert!(owner.stop_for_update(Some(&current.confirmation)));
        drop(read);
    }

    #[tokio::test]
    async fn project_retirement_and_new_admission_are_atomic() {
        for _ in 0..32 {
            let owner = lifecycle();
            let address = ProjectAddress {
                machine_id: Uuid::new_v4(),
                project_id: "target".into(),
            };
            let work = Work::Operation {
                operation: "new operation".into(),
                address: RequestAddress::Project {
                    project: address.clone(),
                },
            };
            let admitting = owner.clone();
            let lease = tokio::task::spawn_blocking(move || admitting.admit(work));
            let retirement = owner.begin_project_retirement(address, Path::new("/project"));
            // Keep the winner alive until the competing admission finishes.
            let lease = lease.await.unwrap();
            assert_ne!(retirement.is_ok(), lease.is_ok());
        }
    }
}
