//! Local terminal evidence and Routine adapter for the repository turn service.

use std::path::{Path, PathBuf};

use svode_core::git::versions::turns::TurnWrap;
use svode_runtime::agent_sessions::catalog::AgentSession;
use tauri::AppHandle;

use super::delivery::service;

/// Whether a session of the read-model runs in a managed terminal of Svode,
/// and if so its turn key and, while a turn of it is known to run, its
/// working directory. A session an ACP connection drives has its turns from
/// the runtime; a status Stage 10 does not know marks no turn.
fn terminal_turn(session: &AgentSession) -> Option<(&str, Option<PathBuf>)> {
    let runtime = session.runtime.as_ref()?;
    if runtime.acp_session.is_some() {
        return None;
    }
    let pty_id = runtime.pty_id.as_deref()?;
    let cwd = session
        .cwd
        .as_deref()
        .or(session.space_path.as_deref())
        .map(PathBuf::from);
    let in_turn = runtime.live && session.status.state.in_turn();
    Some((pty_id, cwd.filter(|_| in_turn)))
}

/// Report known evidence from the managed terminal catalogue.
pub(crate) fn observe_sessions(app: &AppHandle, sessions: &[AgentSession]) {
    let git = service(app);
    for (pty_id, running_dir) in sessions.iter().filter_map(terminal_turn) {
        git.observe_terminal(pty_id, running_dir);
    }
}

pub(crate) async fn routine_began(
    app: &AppHandle,
    repository: &Path,
) -> Result<
    (
        String,
        Option<svode_core::git::version_context::VersionWork>,
    ),
    crate::error::AppError,
> {
    let key = format!(
        "routine:{}",
        ulid::Ulid::new().to_string().to_ascii_lowercase()
    );
    let git = service(app);
    let work =
        svode_core::git::version_context::VersionWork::current().or_else(|| git.local_turn_work());
    let begin = async {
        git.prepare_turn(repository, None).await?;
        git.begin_turn(repository, &key, TurnWrap::Version).await;
        Ok::<_, crate::error::AppError>(())
    };
    match &work {
        Some(work) => work.scope(begin).await?,
        None => begin.await?,
    }
    Ok((key, work))
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_agents::status::{SessionState, SessionStatus, StatusConfidence, StatusSource};
    use svode_runtime::agent_sessions::catalog::AgentSessionRuntime;

    fn session(status: SessionStatus, runtime: Option<AgentSessionRuntime>) -> AgentSession {
        let mut session: AgentSession = serde_json::from_value(serde_json::json!({
            "id": "claude:native:s1",
            "source": "claude-code",
            "sourceSessionId": "s1",
            "title": "Work",
            "titleSource": "cli-title",
            "status": { "state": "unknown", "source": "none", "confidence": "approximate" },
            "scopeKind": "space",
            "scopeStatus": "ready",
            "scopeConfidence": "exact",
            "cwd": "/project/Space",
            "lastActivityAt": "2026-10-31T00:00:00Z",
            "capabilities": { "canResume": false }
        }))
        .expect("session");
        session.status = status;
        session.runtime = runtime;
        session
    }

    fn pty(live: bool) -> Option<AgentSessionRuntime> {
        Some(AgentSessionRuntime {
            pty_id: Some("p1".into()),
            pid: None,
            live,
            last_output_at: None,
            last_input_at: None,
            acp_session: None,
            approximate_binding: false,
        })
    }

    fn known(state: SessionState) -> SessionStatus {
        SessionStatus {
            state,
            source: StatusSource::NativeStatusReader,
            confidence: StatusConfidence::Approximate,
        }
    }

    #[test]
    fn a_terminal_session_marks_a_turn_only_with_a_known_running_status() {
        let running = session(known(SessionState::Running), pty(true));
        assert_eq!(
            terminal_turn(&running),
            Some(("p1", Some(PathBuf::from("/project/Space"))))
        );
        // A status Stage 10 does not know defers nothing.
        let unknown = session(SessionStatus::unknown(), pty(true));
        assert_eq!(terminal_turn(&unknown), Some(("p1", None)));
        // An idle session and a terminal whose process ended end the turn.
        let idle = session(known(SessionState::Idle { stop_reason: None }), pty(true));
        assert_eq!(terminal_turn(&idle), Some(("p1", None)));
        let exited = session(known(SessionState::Running), pty(false));
        assert_eq!(terminal_turn(&exited), Some(("p1", None)));
    }

    #[test]
    fn sessions_outside_a_terminal_or_driven_over_acp_are_not_terminal_turns() {
        assert_eq!(
            terminal_turn(&session(known(SessionState::Running), None)),
            None
        );
        let mut acp = pty(true);
        acp.as_mut().unwrap().acp_session = Some(svode_agents::identity::SessionKey::from_acp(
            "claude-code",
            "s1",
            false,
        ));
        assert_eq!(
            terminal_turn(&session(known(SessionState::Running), acp)),
            None
        );
    }
}
