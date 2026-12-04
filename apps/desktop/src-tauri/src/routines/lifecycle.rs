//! Desktop lifecycle sink of a Routine run launched over ACP: it maps the
//! status and outcome of its session onto the shared operational
//! persistence owner.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sqlx::SqlitePool;
use svode_core::routines::operational::{reconcile_agent_session, record_terminal_outcome};

use crate::AppError;
use svode_agents::status::{SessionState, StopReason};
use svode_core::routines::model::{
    ResolvedRoutineOwner, RoutineInvalidationPayload, RoutineRunTerminalStatus,
};

/// The persisted run outcome of a session status. `routine_runs` keeps its
/// own format, so rows written before the session status vocabulary read
/// unchanged.
fn run_terminal_status(state: SessionState) -> RoutineRunTerminalStatus {
    match state {
        SessionState::Idle {
            stop_reason: Some(StopReason::Error),
        } => RoutineRunTerminalStatus::Failed,
        SessionState::Idle {
            stop_reason: Some(StopReason::Cancelled | StopReason::Interrupted),
        } => RoutineRunTerminalStatus::Stopped,
        SessionState::Idle { .. } => RoutineRunTerminalStatus::Done,
        SessionState::Running | SessionState::RequiresAction { .. } | SessionState::Unknown => {
            RoutineRunTerminalStatus::Unknown
        }
    }
}

/// The persisted `session_status` value of a session status.
fn run_session_status(state: SessionState) -> &'static str {
    if state.in_turn() {
        "active"
    } else if state == SessionState::Unknown {
        "unknown"
    } else {
        run_terminal_status(state).as_str()
    }
}

/// How the turn of a run's session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunOutcomeEvidence {
    pub state: SessionState,
    pub reason: String,
    pub observed_at: String,
}

pub(crate) struct RoutineRunLifecycleSink {
    pool: Mutex<SqlitePool>,
    store: Arc<svode_core::routines::store_state::RoutineStoreState>,
    key: crate::index::IndexKey,
    space_dir: PathBuf,
    routine_run_id: String,
    invalidation: Option<(tauri::AppHandle, RoutineInvalidationPayload)>,
    /// The turn of the run's repository (Stage 11 1.E «Рутины»), ended by
    /// the run's outcome.
    turn: Mutex<Option<(String, crate::project_runtime::ProjectClaim)>>,
}

impl RoutineRunLifecycleSink {
    #[cfg(test)]
    pub(crate) fn new(
        pool: SqlitePool,
        store: Arc<svode_core::routines::store_state::RoutineStoreState>,
        key: crate::index::IndexKey,
        space_dir: PathBuf,
        routine_run_id: String,
    ) -> Self {
        Self {
            pool: Mutex::new(pool),
            store,
            key,
            space_dir,
            routine_run_id,
            invalidation: None,
            turn: Mutex::new(None),
        }
    }

    pub(crate) fn with_invalidation(
        pool: SqlitePool,
        store: Arc<svode_core::routines::store_state::RoutineStoreState>,
        key: crate::index::IndexKey,
        space_dir: PathBuf,
        routine_run_id: String,
        app: tauri::AppHandle,
        owner: &ResolvedRoutineOwner,
        turn: String,
        claim: crate::project_runtime::ProjectClaim,
    ) -> Self {
        Self {
            pool: Mutex::new(pool),
            store,
            key,
            space_dir,
            routine_run_id,
            invalidation: Some((app, RoutineInvalidationPayload::from_owner(owner))),
            turn: Mutex::new(Some((turn, claim))),
        }
    }

    pub(crate) fn version_work(&self) -> Option<svode_core::git::version_context::VersionWork> {
        self.turn
            .lock()
            .ok()?
            .as_ref()
            .and_then(|(key, _)| svode_core::git::versions::turns::work_for_turn(key))
    }

    /// The run ended: so does its turn, once.
    fn end_turn(&self) {
        let turn = self.turn.lock().ok().and_then(|mut turn| turn.take());
        if let (Some((app, _)), Some((turn, claim))) = (&self.invalidation, turn) {
            crate::git::delivery::service(app)
                .end_turn_later_holding(turn, crate::project_runtime::turn_hold(Some(claim)));
        }
    }

    fn emit_invalidation(&self) {
        if let Some((app, payload)) = &self.invalidation {
            super::emit_invalidation(app, payload.clone());
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the tokio blocking pool (spawn_blocking in routines::acp_launch) or on the desktop-exit thread (RoutineAcpLaunches::record_exit), never on the main thread"
    )]
    fn current_pool(&self) -> Result<SqlitePool, AppError> {
        let mut pool = self
            .pool
            .lock()
            .map_err(|_| AppError::General("routine run lifecycle pool lock poisoned".into()))?;
        if pool.is_closed() {
            let store = self.store.clone();
            let key = self.key.clone();
            let space_dir = self.space_dir.clone();
            *pool = tauri::async_runtime::block_on(async move {
                store.reopen_current(&key, &space_dir).await
            })?;
        }
        Ok(pool.clone())
    }

    /// Records the run's outcome and ends its turn.
    pub(crate) fn record_outcome(&self, evidence: &RunOutcomeEvidence) -> Result<(), AppError> {
        let result = self.record_terminal_outcome(evidence);
        self.end_turn();
        result
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the blocking lifecycle sink records the outcome before releasing its project claim"
    )]
    fn record_terminal_outcome(&self, evidence: &RunOutcomeEvidence) -> Result<(), AppError> {
        let pool = self.current_pool()?;
        tauri::async_runtime::block_on(record_terminal_outcome(
            &pool,
            &self.routine_run_id,
            run_terminal_status(evidence.state),
            None,
            &evidence.reason,
            &evidence.observed_at,
        ))?;
        self.emit_invalidation();
        Ok(())
    }

    /// Records the session status of the run while its turn runs.
    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the tokio blocking pool (spawn_blocking in routines::acp_launch) or on the desktop-exit thread (RoutineAcpLaunches::record_exit), never on the main thread"
    )]
    pub(crate) fn reconcile_agent_session(
        &self,
        source_session_id: &str,
        agent_session_id: &str,
        session_state: SessionState,
        observed_at: &str,
    ) -> Result<(), AppError> {
        let pool = self.current_pool()?;
        tauri::async_runtime::block_on(reconcile_agent_session(
            &pool,
            &self.routine_run_id,
            source_session_id,
            agent_session_id,
            run_session_status(session_state),
            observed_at,
        ))?;
        self.emit_invalidation();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use tempfile::tempdir;

    use super::*;
    use svode_core::routines::model::{
        RoutineAction, RoutineDefinition, RoutineLiveEvidence, RoutineTrigger,
    };
    use svode_core::routines::operational::{NewRoutineRun, create_run, latest_run_record};

    #[tokio::test]
    async fn routine_run_mapping_survives_outcome_and_session_reconciliation() {
        let temp = tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join(".svode")).unwrap();
        let key = crate::index::IndexKey::Root(temp.path().to_path_buf());
        let store = Arc::new(svode_core::routines::store_state::RoutineStoreState::new());
        let pool = store.get_or_create(&key, temp.path()).await.unwrap();
        let definition = RoutineDefinition {
            name: Some("Review".into()),
            description: None,
            enabled: None,
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "agent:01arz3ndektsv4rrffq69g5fav".into(),
            },
            body: "Review the backlog".into(),
        };

        create_run(
            &pool,
            NewRoutineRun {
                routine_run_id: "run-one",
                routine_id: "routine-one",
                owner_path: ".",
                trigger_type: "manual",
                definition_fingerprint: "fingerprint",
                definition_json: &serde_json::to_string(&definition).unwrap(),
                launch_id: "launch-one",
                source: "codex",
                source_session_id: Some("s1"),
                agent_session_id: "codex:s1",
                created_at: "2026-08-07T10:00:00Z",
                launch: &svode_core::routines::model::RoutineRunLaunch::Acp,
            },
        )
        .await
        .unwrap();
        reconcile_agent_session(
            &pool,
            "run-one",
            "s1",
            "codex:s1",
            "active",
            "2026-08-07T10:00:01Z",
        )
        .await
        .unwrap();

        let before = latest_run_record(&pool, ".", "routine-one")
            .await
            .unwrap()
            .unwrap();
        let live = RoutineLiveEvidence::new(HashSet::from(["run-one".to_string()]));
        assert!(before.blocks_relaunch(&live));

        reconcile_agent_session(
            &pool,
            "run-one",
            "source-one",
            "codex:source-one",
            "done",
            "2026-08-07T10:01:00Z",
        )
        .await
        .unwrap();
        record_terminal_outcome(
            &pool,
            "run-one",
            RoutineRunTerminalStatus::Done,
            None,
            "turn complete",
            "2026-08-07T10:01:00Z",
        )
        .await
        .unwrap();

        let reconciled = latest_run_record(&pool, ".", "routine-one")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reconciled.source_session_id.as_deref(), Some("source-one"));
        assert_eq!(reconciled.agent_session_id, "codex:source-one");
        assert!(!reconciled.blocks_relaunch(&live));
        assert_eq!(
            reconciled.to_ref(&RoutineLiveEvidence::default()).launch_id,
            "launch-one"
        );

        let sink = RoutineRunLifecycleSink::new(
            pool.clone(),
            store.clone(),
            key.clone(),
            temp.path().to_path_buf(),
            "run-one".into(),
        );
        pool.close().await;
        tokio::task::spawn_blocking(move || {
            sink.reconcile_agent_session(
                "source-after-reload",
                "codex:source-after-reload",
                SessionState::Idle {
                    stop_reason: Some(StopReason::EndTurn),
                },
                "2026-08-07T10:02:00Z",
            )
        })
        .await
        .unwrap()
        .unwrap();

        let reopened = store.reopen_current(&key, temp.path()).await.unwrap();
        let after_reload = latest_run_record(&reopened, ".", "routine-one")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after_reload.source_session_id.as_deref(),
            Some("source-after-reload")
        );
        assert_eq!(after_reload.agent_session_id, "codex:source-after-reload");
        assert!(
            !store
                .get_or_create(&key, temp.path())
                .await
                .unwrap()
                .is_closed()
        );
        store.close_key(&key).await;
    }

    #[test]
    fn session_statuses_keep_the_persisted_run_values() {
        let idle = |stop_reason| SessionState::Idle { stop_reason };
        let cases = [
            (SessionState::Running, "active"),
            (
                SessionState::RequiresAction {
                    request: svode_agents::status::InteractionKind::Question,
                },
                "active",
            ),
            (idle(None), "done"),
            (idle(Some(StopReason::EndTurn)), "done"),
            (idle(Some(StopReason::MaxTokens)), "done"),
            (idle(Some(StopReason::Refusal)), "done"),
            (idle(Some(StopReason::Error)), "failed"),
            (idle(Some(StopReason::Cancelled)), "stopped"),
            (idle(Some(StopReason::Interrupted)), "stopped"),
            (SessionState::Unknown, "unknown"),
        ];
        for (state, persisted) in cases {
            assert_eq!(run_session_status(state), persisted, "{state:?}");
            assert!(RoutineRunTerminalStatus::parse(run_terminal_status(state).as_str()).is_some());
        }
        assert_eq!(
            run_terminal_status(idle(Some(StopReason::Error))),
            RoutineRunTerminalStatus::Failed
        );
    }
}
