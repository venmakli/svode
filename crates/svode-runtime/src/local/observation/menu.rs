//! Shared semantics for the menu bar and notification area. Native hosts own
//! presentation and the lifetime of the single visible confirmation.

use super::{Observation, ServerObserver, ServerState, WorkSummary};
use crate::channel::ChannelError;
use crate::lifecycle::{BootStart, LifecycleStatus, RuntimeMode, StopOutcome};
use crate::local::control::{ControlError, request_stop};
use svode_protocol::{Capability, RuntimeError};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Checking,
    Unknown,
    Stopped,
    Unsupported,
    Switching,
    WaitingForWork,
    Stopping,
    Running,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Running {
    pub mode: RuntimeMode,
    pub work: WorkSummary,
    pub reason: Reason,
    // These can coexist with each other and with service mode.
    pub reading: bool,
    pub recovery: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    Work,
    Connections,
    Permanent,
    Finishing,
    IdleExit,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MenuSummary {
    pub phase: Phase,
    pub login: BootStart,
    pub running: Option<Running>,
    target: Option<Target>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Target {
    generation: String,
    instance: Uuid,
}

impl WorkSummary {
    pub fn total(&self) -> usize {
        match self {
            Self::Detailed(counts) => {
                counts.agents + counts.routines + counts.terminals + counts.other
            }
            Self::Total { total } => *total,
        }
    }
}

impl Running {
    fn new(snapshot: &Observation) -> Self {
        let mode = snapshot.guarantees.mode;
        let reason = if snapshot.counts.total() != 0 {
            Reason::Work
        } else if snapshot.clients != 0 {
            Reason::Connections
        } else if mode == RuntimeMode::Permanent {
            Reason::Permanent
        } else if snapshot.reading || snapshot.recovery {
            Reason::Finishing
        } else {
            Reason::IdleExit
        };
        Self {
            mode,
            work: snapshot.counts.clone(),
            reason,
            reading: snapshot.reading,
            recovery: snapshot.recovery,
        }
    }
}

impl MenuSummary {
    pub fn checking() -> Self {
        Self {
            phase: Phase::Checking,
            login: BootStart::Unknown,
            running: None,
            target: None,
        }
    }

    pub fn from_state(state: &ServerState, login: BootStart) -> Self {
        let mut menu = Self {
            login,
            ..Self::checking()
        };
        menu.phase = match state {
            ServerState::Unknown => Phase::Unknown,
            ServerState::Stopped => Phase::Stopped,
            ServerState::Unsupported => Phase::Unsupported,
            ServerState::Switching => Phase::Switching,
            ServerState::Running {
                snapshot,
                generation,
                waiting_for_update,
            } => {
                menu.running = Some(Running::new(snapshot));
                if snapshot.stopping {
                    Phase::Stopping
                } else if *waiting_for_update {
                    Phase::WaitingForWork
                } else {
                    menu.target = Some(Target {
                        generation: generation.clone(),
                        instance: snapshot.instance_id,
                    });
                    Phase::Running
                }
            }
        };
        menu
    }

    pub fn can_stop(&self) -> bool {
        self.target.is_some()
    }

    pub async fn prepare_stop(&self, observer: &mut ServerObserver) -> StopStep {
        let Some(target) = self.target.clone() else {
            return StopStep::Unavailable;
        };
        let state = observer.inventory().await;
        if let Err(step) = target.check(&state) {
            return step;
        }
        let ServerState::Running { snapshot, .. } = state else {
            return StopStep::Unavailable;
        };
        match snapshot.inventory {
            Some(status) => target.dialog(status),
            None => StopStep::Unavailable,
        }
    }
}

#[derive(Debug)]
pub enum StopStep {
    /// Display even an empty inventory. A second dialog always needs new consent.
    Confirm(StopDialog),
    Replaced,
    Unavailable,
    Protected {
        code: String,
    },
    OutcomeUnknown,
    Stopping,
    Stopped,
}

/// No channel or lease survives while this value is displayed. Cancel drops
/// it. Native handlers take it out of the dialog before dispatching once.
#[derive(Debug)]
pub struct StopDialog {
    target: Target,
    status: Box<LifecycleStatus>,
}

impl Target {
    fn check(&self, state: &ServerState) -> Result<(), StopStep> {
        match state {
            ServerState::Stopped => Err(StopStep::Stopped),
            ServerState::Running {
                snapshot,
                generation,
                waiting_for_update,
            } => {
                if self.generation != *generation || self.instance != snapshot.instance_id {
                    Err(StopStep::Replaced)
                } else if snapshot.stopping {
                    Err(StopStep::Stopping)
                } else if *waiting_for_update {
                    Err(StopStep::Unavailable)
                } else {
                    Ok(())
                }
            }
            _ => Err(StopStep::Unavailable),
        }
    }

    fn dialog(self, status: Box<LifecycleStatus>) -> StopStep {
        if status.instance_id != self.instance {
            StopStep::Replaced
        } else if status.stopping {
            StopStep::Stopping
        } else if status.confirmation.is_empty() {
            StopStep::Unavailable
        } else {
            StopStep::Confirm(StopDialog {
                target: self,
                status,
            })
        }
    }
}

impl StopDialog {
    pub fn status(&self) -> &LifecycleStatus {
        &self.status
    }

    /// Revalidate an open dialog after every change, wake or reconnect.
    pub fn check(&self, state: &ServerState) -> Result<(), StopStep> {
        self.target.check(state)
    }

    pub async fn confirm(self, observer: &mut ServerObserver) -> StopStep {
        if let Err(step) = self.check(&observer.refresh().await) {
            return step;
        }
        let Ok(Some(client)) = observer.control.join_only().await else {
            return self
                .check(&observer.refresh().await)
                .err()
                .unwrap_or(StopStep::Unavailable);
        };
        if client.hello().instance_id != self.target.instance {
            return StopStep::Replaced;
        }
        if !client.hello().capabilities.contains(&Capability::Lifecycle) {
            return StopStep::Unavailable;
        }
        // Installation selection can change while verifying the installed image.
        if let Err(step) = self.check(&observer.refresh().await) {
            return step;
        }
        let reply = request_stop(&client, Some(self.status.confirmation)).await;
        drop(client);
        match reply {
            Ok(StopOutcome::Stopping) => StopStep::Stopping,
            Ok(StopOutcome::NeedsConfirmation { status }) => self.target.dialog(Box::new(status)),
            Err(ControlError::Channel(ChannelError::Operation(RuntimeError::Operation {
                code,
                ..
            }))) => StopStep::Protected { code },
            Err(_) => self.target.after_lost_reply(observer).await,
        }
    }
}

impl Target {
    async fn after_lost_reply(&self, observer: &mut ServerObserver) -> StopStep {
        // Only a fresh absence proof permits success. Never replay a mutation.
        match self.check(&observer.refresh().await) {
            Err(StopStep::Stopped) => StopStep::Stopped,
            Err(StopStep::Stopping) => StopStep::Stopping,
            Err(StopStep::Replaced) => StopStep::Replaced,
            _ => StopStep::OutcomeUnknown,
        }
    }
}
