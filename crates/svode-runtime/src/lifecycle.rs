//! Admission and shutdown of an independently served runtime instance.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use svode_agents::identity::SessionKey;
use tokio::sync::watch;
use uuid::Uuid;

use crate::channel::{RequestAddress, ResolvedAddress};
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
    work: BTreeMap<u64, Work>,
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
        let mut state = self.0.state.lock().unwrap();
        if state.stopping {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        state.revision += 1;
        let id = state.revision;
        state.work.insert(id, work);
        Ok(WorkLease {
            owner: self.clone(),
            id,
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

/// Keeps accepted work visible and prevents idle shutdown until the work exits.
pub struct WorkLease {
    owner: Lifecycle,
    id: u64,
}

impl Drop for WorkLease {
    fn drop(&mut self) {
        let mut state = self.owner.0.state.lock().unwrap();
        state.work.remove(&self.id);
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
}
