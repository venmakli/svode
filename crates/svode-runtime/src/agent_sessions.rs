pub mod catalog;

use std::path::PathBuf;

use serde::Serialize;
use svode_agents::activity::{DetailOutcome, MediaOutcome, SessionDelta, SessionSnapshot};
use svode_agents::adapters::LaunchUnavailable;
use svode_agents::drafts::AgentDeclaration;
use svode_agents::identity::SessionKey;
use svode_agents::interaction::{AnswerOutcome, InteractionAnswer};
use svode_agents::native_settings::SessionValues;
use svode_agents::prompt::PromptPart;
use svode_agents::turns::TurnMark;
use svode_agents::writer::ExternalLiveness;
use svode_agents::{AgentCheck, SettingValue};

use crate::error::AppError;
use crate::registry::operations;
use crate::{Address, RuntimeError};
use catalog::{AgentSessionsHotStatusResult, AgentSessionsListResult};

/// What a draft shows for its agent: a new session draft, an Actor binding
/// or the device's default agent (Stage 11 `03`).
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftAgent {
    /// Present while a ready agent's connection is held for the draft.
    pub hold: Option<u64>,
    pub check: AgentCheck,
    /// The session the draft created without a prompt, for an agent whose
    /// recorded evidence allows it: its settings and commands show in the
    /// draft, and the first send of a new session goes to it.
    pub session: Option<SessionKey>,
    /// The draft session keeps its values until the first prompt: values
    /// chosen before it apply with the first send (Qwen Code, E6).
    pub keeps_values_until_send: bool,
}

/// What the first send of a new session draft did.
#[derive(Debug, Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum StartedSession {
    /// `session_id` is the catalogue id the session is listed under.
    Started {
        session: SessionKey,
        session_id: String,
        turn_id: String,
    },
    Unavailable {
        reason: LaunchUnavailable,
    },
}

/// What opening an existing session in the chat is for (Stage 10 `04`,
/// opening and continuing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenIntent {
    /// Show the history: read it without a writer where the agent has
    /// evidence for it, else attach it once the user confirms.
    Read,
    /// Attach the session for its first send, which is itself the user's
    /// explicit action, unless the native status tells a turn open that
    /// another process may run (DF-231 R1, R2).
    Send,
    /// Attach the session: the user confirmed this one attempt.
    Confirmed,
}

/// What opening an existing session in the chat did (Stage 10 `04`,
/// opening and continuing).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SessionOpening {
    /// The chat follows the session: the runtime drives it, attached it or
    /// read its history; the snapshot's writer tells which. `liveness` is
    /// what Svode knows about other writers before the chat continues it.
    Opened {
        session: SessionKey,
        liveness: ExternalLiveness,
        /// A session read without a writer: the values its own last turn
        /// gives attaching it where the user chose none (DF-171 R2).
        #[serde(skip_serializing_if = "Option::is_none")]
        session_values: Option<SessionValues>,
    },
    /// Attaching the session needs the user's confirmation of this attempt:
    /// nothing tells whether another process writes to it. `turn_open`:
    /// the agent's native status tells a turn open, which attaching may
    /// interrupt if another process still runs it (DF-177 R2).
    ConfirmationRequired {
        turn_open: bool,
    },
    /// Another process writes to the session; manual fallback only.
    ExternalActive,
    /// A managed terminal of Svode drives the session.
    TerminalActive,
    /// The agent opens neither this session nor existing sessions at all.
    Unsupported,
    Unavailable {
        reason: LaunchUnavailable,
    },
    AuthRequired {
        message: String,
    },
}

/// One message of a subscription channel: the snapshot first, then the
/// deltas after it in seq order.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum ActivityMessage {
    Snapshot(Box<SessionSnapshot>),
    Delta(SessionDelta),
}

operations! {
    capability AgentSessions;

    trait AgentRuntimeOperations {
        Subscribe => agent_runtime_subscribe(session: SessionKey)
          -> u64, RuntimeError; Host, Subscription; |_p| Address::Host;
        Unsubscribe => agent_runtime_unsubscribe(subscription: u64)
          -> (), AppError; Host, Subscription; |_p| Address::Host;
        Detail => agent_runtime_detail(session: SessionKey, item_id: String)
          -> DetailOutcome, AppError; Host, Read; |_p| Address::Host;
        Media => agent_runtime_media(session: SessionKey, item_id: String, segment_id: String)
          -> MediaOutcome, AppError; Host, Read; |_p| Address::Host;
        Prompt => agent_runtime_prompt(session: SessionKey, prompt: Vec<PromptPart>, mark: Option<TurnMark>)
          -> String, AppError; Host, Create; |_p| Address::Host;
        SetSetting => agent_runtime_set_setting(session: SessionKey, value: SettingValue)
          -> (), AppError; Host, Change; |_p| Address::Host;
        Cancel => agent_runtime_cancel(session: SessionKey)
          -> (), AppError; Host, Change; |_p| Address::Host;
        Answer => agent_runtime_answer(session: SessionKey, interaction: String, answer: InteractionAnswer)
          -> AnswerOutcome, AppError; Host, Change; |_p| Address::Host;
        Check => agent_runtime_check(agent: String)
          -> AgentCheck, AppError; Host, Read; |_p| Address::Host;
        HoldDraft => agent_runtime_hold_draft(agent: String, cwd: PathBuf)
          -> DraftAgent, AppError; Host, Subscription; |_p| Address::Host;
        LastDeclarations => agent_runtime_last_declarations(agent: String)
          -> Vec<AgentDeclaration>, AppError; Host, Read; |_p| Address::Host;
        ReleaseDraft => agent_runtime_release_draft(hold: u64)
          -> (), AppError; Host, Subscription; |_p| Address::Host;
        StartSession => agent_runtime_start_session(agent: String, cwd: PathBuf, settings: Vec<SettingValue>,
          prompt: Vec<PromptPart>, hold: Option<u64>, mark: Option<TurnMark>)
          -> StartedSession, AppError; Host, Create; |_p| Address::Host;
        OpenSession => agent_runtime_open_session(project_path: String, session_id: String,
          intent: OpenIntent, settings: Vec<SettingValue>)
          -> SessionOpening, AppError; Project, Change; |p| Address::Project(&p.project_path);
        ReleaseSession => agent_runtime_release_session(session: SessionKey)
          -> (), AppError; Host, Change; |_p| Address::Host;
    }

    trait AgentSessionsOperations {
        List => agent_sessions_list(project_path: String)
          -> AgentSessionsListResult, AppError; Project, Read; |p| Address::Project(&p.project_path);
        ListSaved => agent_sessions_list_saved(project_path: String)
          -> AgentSessionsListResult, AppError; Project, Read; |p| Address::Project(&p.project_path);
        Refresh => agent_sessions_refresh(project_path: String)
          -> AgentSessionsListResult, AppError; Project, Read; |p| Address::Project(&p.project_path);
        HoldCatalog => agent_sessions_hold_catalog()
          -> u64, AppError; Host, Subscription; |_p| Address::Host;
        RaiseCatalog => agent_sessions_raise_catalog()
          -> (), AppError; Host, Subscription; |_p| Address::Host;
        ReleaseCatalog => agent_sessions_release_catalog(hold: u64)
          -> (), AppError; Host, Subscription; |_p| Address::Host;
        HotStatus => agent_sessions_hot_status(project_path: String, session_ids: Vec<String>)
          -> AgentSessionsHotStatusResult, AppError; Project, Read; |p| Address::Project(&p.project_path);
    }
}
