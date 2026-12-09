//! Connection-owned context for local Desktop automation. It is not work,
//! project admission, a service approval or a scheduler.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::Lifecycle;
use crate::channel::ResolvedAddress;
use crate::identity::RuntimeHost;
use crate::project_open::KnownProject;
use crate::registry::{ChannelReply, Invocation, decode_parameters, encode_result};
use crate::{Capability, ChannelCapability, ChannelRegistry, Kind, RuntimeError, Scope};

pub const SET_LOCAL_AUTOMATION_HOLD: &str = "runtime_local_automation_hold";
pub const LOCAL_AUTOMATION_CONTEXT: &str = "runtime_local_automation_context";

/// The scheduler's *candidate registrations*, not evidence that a project is
/// ready, claimed, has its automation enabled or can dispatch. The normal
/// execution owner must still evaluate those conditions and admit the work.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalAutomationContext {
    pub active_connections: usize,
    pub candidates: Vec<KnownProject>,
}

impl Lifecycle {
    fn local_automation_clients(&self) -> usize {
        let state = self.0.state.lock().unwrap();
        if state.stopping {
            0
        } else {
            state.local_automation_clients
        }
    }

    /// The registered set the old Desktop scheduler used, read from the
    /// current installation rather than cached per client or discovered from
    /// disk. No hold means no new local-client automation, even if another
    /// kind of client or a previously accepted work item keeps the server up.
    /// The permanent service's independent approval policy is unchanged.
    pub fn local_automation_context(
        &self,
        runtime: &RuntimeHost,
    ) -> Result<LocalAutomationContext, RuntimeError> {
        if runtime.identity().instance_id != self.0.instance_id {
            return Err(RuntimeError::AddressDenied);
        }
        if self.local_automation_clients() == 0 {
            return Ok(LocalAutomationContext {
                active_connections: 0,
                candidates: Vec::new(),
            });
        }
        let records = runtime.projects();
        // Do not expose a candidate set if Stop or the last detachment won
        // while the short registry read was underway.
        let active_connections = self.local_automation_clients();
        let candidates = match active_connections {
            0 => Vec::new(),
            _ => records
                .map_err(crate::error::AppError::from)?
                .spaces
                .into_iter()
                .map(|entry| KnownProject {
                    address: runtime.local_project_address(entry.id),
                    path: entry.path,
                })
                .collect(),
        };
        Ok(LocalAutomationContext {
            active_connections,
            candidates,
        })
    }

    fn acquire_local_automation(&self) -> Result<LocalAutomationLease, RuntimeError> {
        let mut state = self.0.state.lock().unwrap();
        if state.stopping {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        state.local_automation_clients += 1;
        Ok(LocalAutomationLease(self.clone()))
    }
}

struct LocalAutomationLease(Lifecycle);

impl Drop for LocalAutomationLease {
    fn drop(&mut self) {
        self.0.0.state.lock().unwrap().local_automation_clients -= 1;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextParameters {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldParameters {
    enabled: bool,
}

impl ChannelRegistry {
    /// Bind only on the server's OS-authenticated bare Interface branch. An
    /// explicit connection interest, not the caller's advertised ClientClass,
    /// enrols the hold. Paired, Agent and ordinary catalogue clients don't
    /// acquire it just by joining. The connection registry owns the lease.
    pub fn with_local_automation(mut self, runtime: Arc<RuntimeHost>) -> Self {
        let lifecycle = self
            .lifecycle
            .clone()
            .expect("local automation requires the runtime lifecycle");
        let held = Arc::new(Mutex::new(None::<LocalAutomationLease>));
        self.push(ChannelCapability {
            capability: Capability::LocalAutomationHold,
            select: crate::registry::OperationMembership::Interface(|name| match name {
                SET_LOCAL_AUTOMATION_HOLD => Some((Scope::Host, Kind::Subscription)),
                LOCAL_AUTOMATION_CONTEXT => Some((Scope::Host, Kind::Read)),
                _ => None,
            }),
            dispatch: Box::new(move |name, invocation| {
                let read_context = name == LOCAL_AUTOMATION_CONTEXT;
                let lifecycle = lifecycle.clone();
                let runtime = runtime.clone();
                let held = held.clone();
                Box::pin(async move {
                    let Invocation::Channel {
                        params,
                        address: ResolvedAddress::Host,
                        ..
                    } = invocation
                    else {
                        return Err(RuntimeError::AddressDenied);
                    };
                    if read_context {
                        decode_parameters::<ContextParameters>(serde_json::Value::Object(params))?;
                        // A corrupt catalogue is a read error, not a reason
                        // to sever the already admitted Home connection.
                        let context = tokio::task::spawn_blocking(move || {
                            lifecycle.local_automation_context(&runtime)
                        })
                        .await
                        .map_err(|_| RuntimeError::RuntimeUnavailable)??;
                        return Ok(ChannelReply {
                            encoded: encode_result(context, true).await?,
                            stop: None,
                        });
                    }
                    let HoldParameters { enabled } =
                        decode_parameters(serde_json::Value::Object(params))?;
                    {
                        let mut hold = held.lock().unwrap();
                        if enabled {
                            if hold.is_none() {
                                *hold = Some(lifecycle.acquire_local_automation()?);
                            } else if lifecycle.local_automation_clients() == 0 {
                                return Err(RuntimeError::RuntimeUnavailable);
                            }
                        } else {
                            hold.take();
                        }
                    }
                    // Enrolment itself neither reads the registry nor
                    // requires a project to be valid/open.
                    Ok(ChannelReply {
                        encoded: encode_result((), false).await?,
                        stop: None,
                    })
                })
            }),
            routine_outcome: None,
            authorize_outcome: Box::new(|_| {
                Box::pin(async { Err(RuntimeError::CapabilityUnavailable) })
            }),
        });
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::RequestAddress;
    use crate::lifecycle::{
        BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, StopOutcome,
        Supervisor, Work,
    };
    use svode_core::project::registry;

    #[test]
    fn automation_interest_does_not_change_the_work_fence_or_keep_work_alive() {
        let fixture = tempfile::tempdir().unwrap();
        let runtime = RuntimeHost::open(fixture.path()).unwrap();
        let lifecycle = Lifecycle::new(
            runtime.identity().instance_id,
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager,
                action: OwnerAction::ConfigureSupervisor,
            },
        );
        registry::add(fixture.path(), "registered", "/registered").unwrap();
        let initial = lifecycle.status();
        let first = lifecycle.acquire_local_automation().unwrap();
        assert_eq!(lifecycle.status(), initial);
        assert_eq!(
            lifecycle
                .local_automation_context(&runtime)
                .unwrap()
                .candidates
                .len(),
            1
        );
        let work = lifecycle
            .admit(Work::Operation {
                operation: "accepted".into(),
                address: RequestAddress::Host,
            })
            .unwrap();
        let active = lifecycle.status();
        drop(first);
        assert!(
            lifecycle
                .local_automation_context(&runtime)
                .unwrap()
                .candidates
                .is_empty()
        );
        assert_eq!(
            lifecycle.status(),
            active,
            "detach does not settle accepted work"
        );
        assert!(!lifecycle.stop_if_idle());
        let second = lifecycle.acquire_local_automation().unwrap();
        assert!(matches!(
            lifecycle.request_stop(None),
            Ok((StopOutcome::NeedsConfirmation { .. }, None))
        ));
        assert!(matches!(
            lifecycle.request_stop(Some(active.confirmation)),
            Ok((StopOutcome::Stopping, Some(_)))
        ));
        assert!(
            lifecycle
                .local_automation_context(&runtime)
                .unwrap()
                .candidates
                .is_empty()
        );
        assert!(matches!(
            lifecycle.acquire_local_automation(),
            Err(RuntimeError::RuntimeUnavailable)
        ));
        drop(second);
        drop(work);
    }
}
