pub mod catalog;

use std::path::PathBuf;

use serde::Serialize;
use svode_agents::activity::{DetailOutcome, MediaOutcome};
use svode_agents::adapters::LaunchUnavailable;
use svode_agents::drafts::AgentDeclaration;
use svode_agents::host::session_types::{DraftAgent, OpenIntent, SessionOpening};
use svode_agents::identity::SessionKey;
use svode_agents::interaction::{AnswerOutcome, InteractionAnswer};
use svode_agents::prompt::PromptPart;
use svode_agents::turns::TurnMark;
use svode_agents::{AgentCheck, SettingValue};

use crate::error::AppError;
use crate::registry::operations;
use crate::{Address, RuntimeError};
use catalog::{AgentSessionsHotStatusResult, AgentSessionsListResult};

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
