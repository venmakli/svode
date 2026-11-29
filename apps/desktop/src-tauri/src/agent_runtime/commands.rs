//! Desktop host for the agent runtime operations.

use std::path::PathBuf;
use std::sync::Arc;

use svode_agents::activity::{DetailOutcome, MediaOutcome};
use svode_agents::drafts::AgentDeclaration;
use svode_agents::host::session_types::{DraftAgent, OpenIntent, SessionOpening};
use svode_agents::host::sessions::{AgentClientId, AgentSessionHost, SessionStart};
use svode_agents::identity::SessionKey;
use svode_agents::interaction::{AnswerOutcome, InteractionAnswer};
use svode_agents::prompt::PromptPart;
use svode_agents::turns::TurnMark;
use svode_agents::{AgentCheck, SettingValue};
use svode_runtime::RuntimeError;
use svode_runtime::agent_sessions::{AgentRuntimeOperations, StartedSession};
use tauri::Manager;

use super::WebviewClients;
use crate::agent_sessions::AgentSessionsState;
use crate::agent_sessions::chat::{chat_target, native_session_settings};
use crate::agent_sessions::types::catalog_session_id;
use crate::error::AppError;
use crate::runtime::LocalRuntime;
use crate::terminal::TerminalManager;
use svode_core::agent_adapters::AgentId;

impl AgentRuntimeOperations for LocalRuntime<'_> {
    /// Opens a delivery of the session's snapshot and deltas; returns its id.
    async fn agent_runtime_subscribe(&self, session: SessionKey) -> Result<u64, RuntimeError> {
        let state = self.app.state::<Arc<AgentSessionHost>>();
        let stream = self
            .stream
            .clone()
            .ok_or_else(|| RuntimeError::InvalidParameters {
                message: "A runtime stream channel is required".into(),
            })?;
        Ok(state
            .subscribe(self.agent_client(&state), &session, move |message| {
                stream.send(message)
            })
            .map_err(AppError::from)?)
    }

    async fn agent_runtime_unsubscribe(&self, subscription: u64) -> Result<(), AppError> {
        let state = self.app.state::<Arc<AgentSessionHost>>();
        state.unsubscribe(self.agent_client(&state), subscription);
        Ok(())
    }

    async fn agent_runtime_detail(
        &self,
        session: SessionKey,
        item_id: String,
    ) -> Result<DetailOutcome, AppError> {
        let state = self.app.state::<Arc<AgentSessionHost>>();
        Ok(state.runtime().detail(&session, &item_id))
    }

    /// The data of a media segment the runtime holds for an item (Stage 10
    /// `08` R1).
    async fn agent_runtime_media(
        &self,
        session: SessionKey,
        item_id: String,
        segment_id: String,
    ) -> Result<MediaOutcome, AppError> {
        let state = self.app.state::<Arc<AgentSessionHost>>();
        Ok(state.runtime().media(&session, &item_id, &segment_id))
    }

    /// Returns the turn id once the runtime accepted the prompt. `mark` is the
    /// request of the composer draft the prompt was sent from, such as
    /// «Зафиксировать с агентом» (Stage 11 1.E); a plain prompt has none.
    async fn agent_runtime_prompt(
        &self,
        session: SessionKey,
        prompt: Vec<PromptPart>,
        mark: Option<TurnMark>,
    ) -> Result<String, AppError> {
        let state = self.app.state::<Arc<AgentSessionHost>>();
        Ok(state.runtime().prompt_with(&session, &prompt, mark)?)
    }

    /// Changes a declared setting of the session (C6); returns once the agent
    /// confirmed the value.
    async fn agent_runtime_set_setting(
        &self,
        session: SessionKey,
        value: SettingValue,
    ) -> Result<(), AppError> {
        let state = self.app.state::<Arc<AgentSessionHost>>();
        Ok(state.runtime().set_setting(&session, &value).await?)
    }

    async fn agent_runtime_cancel(&self, session: SessionKey) -> Result<(), AppError> {
        let state = self.app.state::<Arc<AgentSessionHost>>();
        Ok(state.runtime().cancel(&session)?)
    }

    async fn agent_runtime_answer(
        &self,
        session: SessionKey,
        interaction: String,
        answer: InteractionAnswer,
    ) -> Result<AnswerOutcome, AppError> {
        let state = self.app.state::<Arc<AgentSessionHost>>();
        Ok(state.runtime().answer(&session, &interaction, answer)?)
    }

    /// The user's explicit check of an agent: starts it, runs `initialize` and
    /// closes it unless something else needs the connection.
    async fn agent_runtime_check(&self, agent: String) -> Result<AgentCheck, AppError> {
        let connections = self.app.state::<Arc<AgentSessionHost>>();
        Ok(connections.check(&agent).await)
    }

    /// A draft chose `agent` in the Space `cwd` — a new session draft, an Actor
    /// binding or the device's default agent: its connection starts (a C1
    /// boundary) so its readiness shows before the first prompt, with the
    /// draft's session where the agent has evidence for it (Stage 11 `03`).
    async fn agent_runtime_hold_draft(
        &self,
        agent: String,
        cwd: PathBuf,
    ) -> Result<DraftAgent, AppError> {
        let connections = self.app.state::<Arc<AgentSessionHost>>();
        session_dir(&cwd)?;
        Ok(connections
            .hold_draft(self.agent_client(&connections), &agent, &cwd)
            .await)
    }

    /// What `agent` declared last on this device, per model, the latest first:
    /// the values a draft shows without a draft session (Stage 11 `03`).
    async fn agent_runtime_last_declarations(
        &self,
        agent: String,
    ) -> Result<Vec<AgentDeclaration>, AppError> {
        let state = self.app.state::<Arc<AgentSessionHost>>();
        Ok(state.runtime().last_declarations(&agent))
    }

    async fn agent_runtime_release_draft(&self, hold: u64) -> Result<(), AppError> {
        let connections = self.app.state::<Arc<AgentSessionHost>>();
        connections.release_draft(self.agent_client(&connections), hold);
        Ok(())
    }

    /// The first send of a new session draft: the session the draft `hold`
    /// created, or a new one in `cwd` with the draft's setting values, takes the
    /// prompt.
    async fn agent_runtime_start_session(
        &self,
        agent: String,
        cwd: PathBuf,
        settings: Vec<SettingValue>,
        prompt: Vec<PromptPart>,
        hold: Option<u64>,
        mark: Option<TurnMark>,
    ) -> Result<StartedSession, AppError> {
        let connections = self.app.state::<Arc<AgentSessionHost>>();
        session_dir(&cwd)?;
        let source = AgentId::parse(&agent)
            .map_err(|error| AppError::General(format!("invalid agent id: {error}")))?;
        match connections
            .start_session_with(
                self.agent_client(&connections),
                &agent,
                &cwd,
                &settings,
                &prompt,
                hold,
                mark,
            )
            .await?
        {
            SessionStart::Started { session, turn_id } => Ok(StartedSession::Started {
                session_id: catalog_session_id(&source, &session),
                session,
                turn_id,
            }),
            SessionStart::Unavailable { reason } => Ok(StartedSession::Unavailable { reason }),
        }
    }

    /// Opens a listed session of the project in the chat (Stage 10 `04`,
    /// opening and continuing) for `intent`: reading its history, attaching
    /// it for the first send or attaching it as the user confirmed. Liveness
    /// and the open turn are read now, so a send decides on what holds when it
    /// attaches (DF-231 R2). `settings` are the values the user chose before
    /// it, applied before any prompt. Never sends a prompt.
    async fn agent_runtime_open_session(
        &self,
        project_path: String,
        session_id: String,
        intent: OpenIntent,
        settings: Vec<SettingValue>,
    ) -> Result<SessionOpening, AppError> {
        let sessions = self.app.state::<AgentSessionsState>();
        let terminal_manager = self.app.state::<TerminalManager>();
        let connections = self.app.state::<Arc<AgentSessionHost>>();
        let sessions = sessions.inner().clone();
        let terminal_manager = terminal_manager.inner().clone();
        let runtime_sessions = connections.runtime().sessions();
        let target = tokio::task::spawn_blocking(move || {
            let target = chat_target(
                &sessions,
                project_path,
                &session_id,
                terminal_manager.list_agent_surfaces()?,
                runtime_sessions,
            )?;
            // A reading shows the values attaching would take from the session's
            // own last turn (DF-171 R2).
            Ok::<_, AppError>(target.map(|target| {
                let native = (intent == OpenIntent::Read)
                    .then(|| native_session_settings(&sessions, &target))
                    .flatten();
                (target, native)
            }))
        })
        .await
        .map_err(|error| AppError::General(format!("Agent sessions task failed: {error}")))??;
        let Some((target, native)) = target else {
            return Ok(SessionOpening::Unsupported);
        };
        Ok(connections
            .open_session(
                &target.agent,
                &target.key,
                target.directory(),
                target.liveness,
                target.turn_open,
                intent,
                &settings,
                native.as_ref(),
            )
            .await?)
    }

    /// The chat stops driving the session between turns, so the terminal can
    /// continue it.
    async fn agent_runtime_release_session(&self, session: SessionKey) -> Result<(), AppError> {
        let connections = self.app.state::<Arc<AgentSessionHost>>();
        Ok(connections.release_session(&session).await?)
    }
}

impl LocalRuntime<'_> {
    pub(crate) fn agent_client(&self, host: &AgentSessionHost) -> AgentClientId {
        self.app
            .state::<WebviewClients>()
            .client(host, self.webview_label)
    }
}

/// A session works in an existing absolute directory.
fn session_dir(cwd: &std::path::Path) -> Result<(), AppError> {
    if cwd.is_absolute() && cwd.is_dir() {
        Ok(())
    } else {
        Err(AppError::PathNotAccessible(
            cwd.to_string_lossy().into_owned(),
        ))
    }
}
