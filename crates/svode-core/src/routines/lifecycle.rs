//! Decision for one attempt after request-key lookup. The server supplies
//! evidence for this exact attempt, never the current turn of an open chat.
//! Production readers and admission switch together with the store migration.

use super::model::{
    RoutineRunLaunch, RoutineRunLiveState, RoutineRunReasonCode, RoutineRunRecord,
    RoutineRunTerminalStatus,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionEvidence {
    /// Includes read errors and an absent writer without proof of owner loss.
    Unverified,
    /// Server Work before the prompt, or an in-progress property action.
    Work,
    OriginalTurn(RoutineRunLiveState),
    /// The original result (including a pre-prompt refusal) is known.
    /// Only its persistence may be retried, even if the owner subsequently exits.
    Finalizing,
    OwnerLost,
    RuntimeStopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Unverified,
    Starting,
    Active(RoutineRunLiveState),
    Finalizing,
    /// The reservation remains until the owner commits the interruption.
    Interrupt(Interruption),
    Finished {
        outcome: RoutineRunTerminalStatus,
        confirm_manual: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interruption {
    OwnerLost,
    RuntimeStopped,
}

impl Interruption {
    pub fn reason(self) -> RoutineRunReasonCode {
        match self {
            Self::OwnerLost => RoutineRunReasonCode::OwnerLost,
            Self::RuntimeStopped => RoutineRunReasonCode::RuntimeStopped,
        }
    }
}

impl RunState {
    pub fn active(self) -> bool {
        matches!(self, Self::Starting | Self::Active(_))
    }

    /// Independent automatic slots may proceed after any committed result.
    /// Explicit callers must also check the predecessor's confirmation.
    pub fn reserved(self) -> bool {
        !matches!(self, Self::Finished { .. })
    }
}

impl RoutineRunRecord {
    pub fn run_state(&self, evidence: ExecutionEvidence) -> RunState {
        use RoutineRunTerminalStatus as Status;

        // Imported rows are history only. Some older ACP records stored
        // their final result exclusively in session_status.
        if self.admission.is_none() {
            return RunState::Finished {
                outcome: self
                    .terminal_status
                    .unwrap_or(match self.session_status.as_deref() {
                        Some("done") => Status::Done,
                        Some("failed") => Status::Failed,
                        Some("stopped") => Status::Stopped,
                        _ => Status::Unknown,
                    }),
                confirm_manual: false,
            };
        }
        if let Some(outcome) = self.terminal_status {
            return RunState::Finished {
                outcome,
                confirm_manual: self.launch == RoutineRunLaunch::Acp
                    && outcome == Status::Interrupted
                    && matches!(
                        self.reason_code,
                        Some(
                            RoutineRunReasonCode::OwnerLost | RoutineRunReasonCode::ConnectionLost
                        )
                    ),
            };
        }
        match evidence {
            ExecutionEvidence::Work if self.launch == RoutineRunLaunch::Runtime => {
                RunState::Active(RoutineRunLiveState::Running)
            }
            ExecutionEvidence::Work
                if self.launch == RoutineRunLaunch::Acp && self.first_prompt_at.is_none() =>
            {
                RunState::Starting
            }
            ExecutionEvidence::OriginalTurn(state)
                if self.launch == RoutineRunLaunch::Acp && self.source_session_id.is_some() =>
            {
                RunState::Active(state)
            }
            ExecutionEvidence::Unverified
            | ExecutionEvidence::OriginalTurn(_)
            | ExecutionEvidence::Work => RunState::Unverified,
            ExecutionEvidence::Finalizing => RunState::Finalizing,
            ExecutionEvidence::OwnerLost => RunState::Interrupt(Interruption::OwnerLost),
            ExecutionEvidence::RuntimeStopped => RunState::Interrupt(Interruption::RuntimeStopped),
        }
    }
}

impl From<bool> for ExecutionEvidence {
    fn from(active: bool) -> Self {
        if active {
            Self::OriginalTurn(RoutineRunLiveState::Running)
        } else {
            Self::Unverified
        }
    }
}
