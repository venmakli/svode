//! Admission and shutdown of an independently served runtime instance.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use svode_agents::identity::SessionKey;
use tokio::sync::watch;
use uuid::Uuid;

use crate::channel::{RequestAddress, ResolvedAddress};
use crate::error::AppError;
use crate::identity::ProjectAddress;
use crate::registry::{ChannelReply, Invocation, decode_parameters, encode_result};
use crate::{Capability, ChannelCapability, Kind, RuntimeError, Scope};

pub const STATUS_OPERATION: &str = "runtime_lifecycle_status";
pub const STOP_OPERATION: &str = "runtime_lifecycle_stop";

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
    /// Confirms exactly this instance and inventory. Any work change invalidates it.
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
    revision: u64,
    next_work_id: u64,
    work: BTreeMap<u64, Work>,
    work_projects: HashMap<u64, ProjectAddress>,
    maintenance: BTreeMap<u64, (ProjectAddress, Work)>,
    retiring: HashSet<ProjectAddress>,
    retired: HashSet<ProjectAddress>,
    stopping: bool,
}

/// One fence for admitted operations, accepted work and runtime teardown.
#[derive(Clone)]
pub struct Lifecycle(Arc<Inner>);

struct Inner {
    instance_id: Uuid,
    guarantees: Guarantees,
    state: Mutex<State>,
    shutdown: watch::Sender<bool>,
}

impl Lifecycle {
    pub fn new(instance_id: Uuid, guarantees: Guarantees) -> Self {
        Self(Arc::new(Inner {
            instance_id,
            guarantees,
            state: Mutex::default(),
            shutdown: watch::Sender::new(false),
        }))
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
        let mut state = self.0.state.lock().unwrap();
        if state.stopping {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        if project.as_ref().is_some_and(|address| {
            state.retiring.contains(address) || state.retired.contains(address)
        }) {
            return Err(RuntimeError::AddressDenied);
        }
        state.revision += 1;
        state.next_work_id += 1;
        let id = state.next_work_id;
        if let Some(project) = project {
            state.work_projects.insert(id, project);
        }
        state.work.insert(id, work);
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
        if state.stopping {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        if state.retiring.contains(&project) || state.retired.contains(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        state.next_work_id += 1;
        let id = state.next_work_id;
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
            && (state.retiring.contains(project) || state.retired.contains(project))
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
        let mut state = self.0.state.lock().unwrap();
        if state.stopping || state.retiring.contains(&project) || state.retired.contains(&project) {
            return Err(AppError::PathNotAccessible(project.project_id));
        }
        let mut work: Vec<_> = state
            .work
            .iter()
            .filter(|(id, work)| {
                state
                    .work_projects
                    .get(id)
                    .map(|owner| owner == &project)
                    .unwrap_or_else(
                        || matches!(work, Work::AgentTurn { cwd, .. } if cwd.starts_with(path)),
                    )
            })
            .map(|(id, work)| ActiveWork {
                id: *id,
                work: work.clone(),
            })
            .collect();
        work.extend(
            state
                .maintenance
                .iter()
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
        state.retiring.insert(project.clone());
        state.revision += 1;
        state.next_work_id += 1;
        let id = state.next_work_id;
        state.work.insert(
            id,
            Work::Operation {
                operation: "delete_project".into(),
                address: RequestAddress::Project {
                    project: project.clone(),
                },
            },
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
                .map(|(id, work)| ActiveWork {
                    id: *id,
                    work: work.clone(),
                })
                .collect(),
            confirmation: self.confirmation(state),
        }
    }

    fn confirmation(&self, state: &State) -> String {
        format!("{}/{}", self.0.instance_id, state.revision)
    }

    /// Used by idle retirement and by a host draining an idle runtime.
    pub fn stop_if_idle(&self) -> bool {
        let mut state = self.0.state.lock().unwrap();
        if state.stopping || !state.work.is_empty() {
            return false;
        }
        state.stopping = true;
        self.0.shutdown.send_replace(true);
        true
    }

    /// Retirement of the active installation uses the same work fence and
    /// exact work inventory as a deliberate stop.
    pub fn stop_for_update(&self, confirmation: Option<&str>) -> bool {
        match confirmation {
            Some(token) => self.request_stop(Some(token.to_owned())).1.is_some(),
            None => self.stop_if_idle(),
        }
    }

    pub async fn until_shutdown(&self) {
        let _ = self.0.shutdown.subscribe().wait_for(|stop| *stop).await;
    }

    fn request_stop(&self, confirmation: Option<String>) -> (StopOutcome, Option<StopReceipt>) {
        let mut state = self.0.state.lock().unwrap();
        if state.stopping {
            return (StopOutcome::Stopping, None);
        }
        let refused = match confirmation {
            Some(token) => token != self.confirmation(&state),
            None => !state.work.is_empty(),
        };
        if refused {
            return (
                StopOutcome::NeedsConfirmation {
                    status: self.snapshot(&state),
                },
                None,
            );
        }

        state.stopping = true;
        (
            StopOutcome::Stopping,
            Some(StopReceipt {
                owner: self.clone(),
            }),
        )
    }

    pub(crate) fn bind_channel(&self) -> ChannelCapability {
        let lifecycle = self.clone();
        ChannelCapability {
            capability: Capability::Lifecycle,
            select: |name| match name {
                STATUS_OPERATION => Some((Scope::Host, Kind::Read)),
                STOP_OPERATION => Some((Scope::Host, Kind::Change)),
                _ => None,
            },
            dispatch: Box::new(move |name, invocation| {
                let lifecycle = lifecycle.clone();
                let status = name == STATUS_OPERATION;
                Box::pin(async move {
                    let Invocation::Channel {
                        params,
                        address: ResolvedAddress::Host,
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
                    let (reply, stop) = lifecycle.request_stop(confirmation);
                    Ok(ChannelReply {
                        encoded: encode_result(reply, true).await?,
                        stop,
                    })
                })
            }),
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
        state.work.remove(&self.id);
        state.work_projects.remove(&self.id);
        state.revision += 1;
    }
}

/// Keeps admitted work under the lifecycle fence for its lifetime.
pub struct WorkLease {
    owner: Lifecycle,
    id: u64,
}

impl Drop for WorkLease {
    fn drop(&mut self) {
        let mut state = self.owner.0.state.lock().unwrap();
        if state.maintenance.remove(&self.id).is_some() {
            return;
        }
        state.work.remove(&self.id);
        state.work_projects.remove(&self.id);
        state.revision += 1;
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
        let (StopOutcome::NeedsConfirmation { status }, None) = owner.request_stop(None) else {
            panic!("stop must show the live work");
        };
        assert_eq!(status.work.len(), 1);
        let two = owner.admit(work()).unwrap();
        assert!(!owner.stop_if_idle());
        assert!(matches!(
            owner.request_stop(Some(status.confirmation)),
            (StopOutcome::NeedsConfirmation { .. }, None)
        ));
        let (StopOutcome::Stopping, Some(receipt)) =
            owner.request_stop(Some(owner.status().confirmation))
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
