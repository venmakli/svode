//! The server owns this attempt from admission through durable settlement.
//! Switch the dispatchers and store together with the new admission index.
use crate::lifecycle::WorkLease;
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
#[cfg(test)]
use svode_agents::status::SessionState;
use svode_agents::{
    AgentRuntime, AgentRuntimeError, ConnectionId, LaunchTerminal, SessionTurnWitness,
    identity::SessionKey, prompt::PromptPart, status::StopReason, turns::TurnHold,
};
#[cfg(test)]
use svode_core::routines::{lifecycle::ExecutionEvidence, model::RoutineRunLiveState};
use svode_core::{
    agent_adapters::AgentId,
    routines::{
        RoutineStoreError,
        model::{
            RoutineExecutionOwner, RoutineLaunchRefusal, RoutineRunLaunch,
            RoutineRunReasonCode as Reason, RoutineRunRecord, RoutineRunTerminalStatus as Status,
        },
        operational::{
            RoutineRunChange as Change, RoutineRunChangeResult as Changed,
            change_admitted_run_checked, read_run_by_id,
        },
    },
};
use tokio::sync::oneshot;

struct Outcome {
    status: Status,
    reason: Option<Reason>,
    refusal: Option<RoutineLaunchRefusal>,
    dispatched_at: Option<DateTime<Utc>>,
    at: DateTime<Utc>,
}

impl From<LaunchTerminal> for Outcome {
    fn from(result: LaunchTerminal) -> Self {
        let (status, reason) = match result.reason {
            StopReason::Cancelled | StopReason::Interrupted if result.shutdown_requested => {
                (Status::Interrupted, Some(Reason::RuntimeStopped))
            }
            StopReason::Cancelled => (Status::Stopped, Some(Reason::Cancelled)),
            StopReason::Interrupted => (Status::Interrupted, Some(Reason::ConnectionLost)),
            StopReason::Error => (Status::Failed, Some(Reason::AgentError)),
            StopReason::EndTurn
            | StopReason::MaxTokens
            | StopReason::MaxTurnRequests
            | StopReason::Refusal => (Status::Done, None),
        };
        Self {
            status,
            reason,
            refusal: None,
            dispatched_at: result.dispatched_at.map(Into::into),
            at: result.observed_at.into(),
        }
    }
}

enum Phase {
    Preparing,
    Awaiting(
        Option<oneshot::Receiver<LaunchTerminal>>,
        SessionTurnWitness,
    ),
    Finalizing(Outcome),
    Finished,
}

pub(crate) struct OriginalTurn {
    id: String,
    owner: RoutineExecutionOwner,
    agent: String,
    session: Option<SessionKey>,
    phase: Phase,
    work: Option<WorkLease>,
    close_git: Option<Box<dyn FnOnce() + Send + Sync>>,
}

fn invalid() -> RoutineStoreError {
    RoutineStoreError::General("Routine attempt no longer matches the original turn".into())
}

impl OriginalTurn {
    /// Constructed only for a newly admitted row, never for a key lookup.
    pub(crate) fn new(
        record: &RoutineRunRecord,
        work: WorkLease,
        close_git: impl FnOnce() + Send + Sync + 'static,
    ) -> Result<Self, RoutineStoreError> {
        let admission = record.admission.as_ref().ok_or_else(invalid)?;
        if record.launch != RoutineRunLaunch::Acp
            || record.terminal_status.is_some()
            || record.source_session_id.is_some()
            || record.first_prompt_at.is_some()
        {
            return Err(invalid());
        }
        Ok(Self {
            id: record.routine_run_id.clone(),
            owner: admission.runtime,
            agent: record.source.clone(),
            phase: Phase::Preparing,
            session: None,
            work: Some(work),
            close_git: Some(Box::new(close_git)),
        })
    }

    async fn link(
        &self,
        pool: &SqlitePool,
        verify: impl Fn() -> Result<(), RoutineStoreError> + Sync,
    ) -> Result<(), RoutineStoreError> {
        if let Some(key) = &self.session {
            let agent = AgentId::parse(&key.agent).map_err(|_| invalid())?;
            let row = read_run_by_id(pool, &self.id).await?.ok_or_else(invalid)?;
            if row.terminal_status.is_some()
                || row.first_prompt_at.is_some()
                || row.source_session_id.is_some()
            {
                return Err(invalid());
            }
            if self.agent != key.agent
                || change_admitted_run_checked(
                    pool,
                    &self.id,
                    self.owner,
                    Utc::now(),
                    Change::LinkSession {
                        source_session_id: &key.session_id,
                        agent_session_id: &crate::agent_sessions::catalog_session_id(&agent, key),
                    },
                    verify,
                )
                .await?
                    != Changed::Applied
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    /// The accepting host publishes the witness on this Work before the
    /// agent sees a prompt. Rechecking that witness is required for every
    /// use of caller authority, including during delayed settlement.
    pub(crate) async fn dispatch(
        &mut self,
        pool: &SqlitePool,
        agents: &AgentRuntime,
        connection: ConnectionId,
        key: SessionKey,
        parts: &[PromptPart],
        hold: TurnHold,
        recheck: impl AsyncFnOnce() -> Result<(), RoutineStoreError>,
        publish: impl FnOnce(SessionTurnWitness) -> Result<(), AgentRuntimeError>,
    ) -> Result<(), RoutineStoreError> {
        if !matches!(self.phase, Phase::Preparing) || self.session.is_some() {
            return Err(invalid());
        }
        self.session = Some(key);
        if let Err(error) = self.link(pool, || Ok(())).await {
            self.failed_before_send(None);
            return Err(error);
        }
        if let Err(error) = recheck().await {
            self.failed_before_send(None);
            return Err(error);
        }
        let mut original = None;
        match agents.prompt_launch_observed(
            connection,
            self.session.as_ref().unwrap(),
            parts,
            hold,
            |turn| {
                original = Some(turn.clone());
                publish(turn)
            },
        ) {
            Ok(receiver) => {
                self.phase =
                    Phase::Awaiting(Some(receiver), original.expect("published launch turn"))
            }
            Err(error) => {
                self.failed_before_send(None);
                return Err(RoutineStoreError::General(error.to_string()));
            }
        }
        Ok(())
    }

    pub(crate) fn refused(
        &mut self,
        left: Option<SessionKey>,
        refusal: RoutineLaunchRefusal,
    ) -> Result<(), RoutineStoreError> {
        if !matches!(self.phase, Phase::Preparing) || self.session.is_some() {
            return Err(invalid());
        }
        self.session = left;
        self.failed_before_send(Some(refusal));
        Ok(())
    }

    pub(crate) fn abort(&mut self, session: SessionKey) {
        if matches!(self.phase, Phase::Preparing) {
            self.session = Some(session);
            self.failed_before_send(None);
        }
    }

    fn failed_before_send(&mut self, refusal: Option<RoutineLaunchRefusal>) {
        let reason = refusal
            .as_ref()
            .map_or(Reason::DispatchFailed, |r| Reason::LaunchRefused {
                reason: r.reason,
            });
        self.phase = Phase::Finalizing(Outcome {
            status: Status::Failed,
            reason: Some(reason),
            refusal,
            dispatched_at: None,
            at: Utc::now(),
        });
    }

    pub(crate) fn take_wait(&mut self) -> Option<OriginalWait> {
        let Phase::Awaiting(receiver, turn) = &mut self.phase else {
            return None;
        };
        Some(OriginalWait(receiver.take()?, turn.turn_id().to_owned()))
    }

    pub(crate) fn complete(
        &mut self,
        observation: OriginalObservation,
    ) -> Result<(), RoutineStoreError> {
        if !matches!(&self.phase,Phase::Awaiting(None,turn) if turn.turn_id()==observation.1) {
            return Err(invalid());
        }
        self.phase = Phase::Finalizing(observation.0.into());
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn observe(&mut self) -> Result<(), RoutineStoreError> {
        let observation = self.take_wait().ok_or_else(invalid)?.observe().await;
        self.complete(observation)
    }

    #[cfg(test)]
    pub(crate) fn evidence(&self, agents: &AgentRuntime) -> ExecutionEvidence {
        match &self.phase {
            Phase::Preparing => ExecutionEvidence::Work,
            Phase::Finalizing(_) => ExecutionEvidence::Finalizing,
            Phase::Awaiting(_, turn) => match agents.current_turn_state(turn) {
                Some(SessionState::Running) => {
                    ExecutionEvidence::OriginalTurn(RoutineRunLiveState::Running)
                }
                Some(SessionState::RequiresAction { .. }) => {
                    ExecutionEvidence::OriginalTurn(RoutineRunLiveState::RequiresAction)
                }
                _ => ExecutionEvidence::Unverified,
            },
            Phase::Finished => ExecutionEvidence::Unverified,
        }
    }

    pub(crate) fn finalizing(&self) -> bool {
        matches!(self.phase, Phase::Finalizing(_))
    }

    #[cfg(test)]
    pub(crate) async fn settle(&mut self, pool: &SqlitePool) -> Result<(), RoutineStoreError> {
        self.settle_checked(pool, || Ok(())).await
    }

    pub(crate) async fn settle_checked(
        &mut self,
        pool: &SqlitePool,
        verify: impl Fn() -> Result<(), RoutineStoreError> + Sync,
    ) -> Result<(), RoutineStoreError> {
        let Phase::Finalizing(outcome) = &self.phase else {
            return Err(invalid());
        };
        let row = read_run_by_id(pool, &self.id).await?.ok_or_else(invalid)?;
        if row.admission.as_ref().map(|a| a.runtime) != Some(self.owner)
            || row.source != self.agent
            || row
                .source_session_id
                .as_ref()
                .is_some_and(|s| Some(s) != self.session.as_ref().map(|key| &key.session_id))
        {
            return Err(invalid());
        }
        if row.terminal_status.is_none() {
            if row.source_session_id.is_none() {
                self.link(pool, &verify).await?;
            }
            if let Some(sent) = outcome.dispatched_at
                && row.first_prompt_at.is_none()
                && change_admitted_run_checked(
                    pool,
                    &self.id,
                    self.owner,
                    sent,
                    Change::FirstPrompt,
                    &verify,
                )
                .await?
                    != Changed::Applied
            {
                return Err(invalid());
            }
            change_admitted_run_checked(
                pool,
                &self.id,
                self.owner,
                outcome.at,
                Change::Settle {
                    status: outcome.status,
                    reason: outcome.reason.clone(),
                    detail: None,
                    refusal: outcome.refusal.as_ref(),
                },
                &verify,
            )
            .await?;
        }
        let stored = read_run_by_id(pool, &self.id).await?.ok_or_else(invalid)?;
        if stored.terminal_status != Some(outcome.status)
            || stored.reason_code != outcome.reason
            || stored.source_session_id.as_ref() != self.session.as_ref().map(|s| &s.session_id)
            || stored.launch_refusal != outcome.refusal
            || stored.first_prompt_at
                != outcome
                    .dispatched_at
                    .map(|sent| sent.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        {
            return Err(invalid());
        }
        self.phase = Phase::Finished;
        if let Some(close) = self.close_git.take() {
            close();
        }
        self.work = None;
        Ok(())
    }
}

pub struct OriginalWait(oneshot::Receiver<LaunchTerminal>, String);
pub struct OriginalObservation(LaunchTerminal, String);

impl OriginalWait {
    pub async fn observe(self) -> OriginalObservation {
        OriginalObservation(
            self.0.await.unwrap_or(LaunchTerminal {
                shutdown_requested: false,
                reason: StopReason::Interrupted,
                dispatched_at: None,
                observed_at: std::time::SystemTime::now(),
            }),
            self.1,
        )
    }
}

#[cfg(test)]
mod tests;
