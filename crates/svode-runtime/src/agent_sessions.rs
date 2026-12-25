mod acp_list;
mod cache;
pub mod catalog;
mod chat;
mod host;
mod live_status;
mod native_catalog;
mod native_status;
pub mod operations_host;
mod origins;
pub mod queue;
mod read_model;
mod reentry;
mod reentry_types;
mod refresh;
mod scope;
mod terminal_agents;
pub mod terminal_evidence;
mod terminal_outcomes;
mod terminal_sessions;
#[cfg(test)]
mod terminal_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
mod types;

pub use host::{AgentSessionCatalog, CatalogTerminals};
pub use live_status::external_liveness;
pub use origins::{
    CatalogOwner, begin_session_origin, bind_session_origin, session_origin_project,
};
pub(crate) use origins::{begin_accepted_work_origin, matches_accepted_work_origin};
pub use reentry_types::*;
pub use scope::{normalize_project_path, resolve_safe_cwd};
pub use terminal_outcomes::{SavedTerminalOutcome, read_terminal_outcomes, save_terminal_outcome};
pub use types::{catalog_session_id, native_writer_key, terminal_resume_argv};

use std::path::PathBuf;
use std::sync::Arc;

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

/// A history link explicitly opened from a Routine. All identities are
/// validated against the current physical source before any provider read.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoutineCatalogTarget {
    pub routine_run_id: String,
    pub launch_id: String,
    pub session_id: String,
    pub space_id: String,
    pub owner_path: String,
    pub owner_kind: svode_core::routines::model::RoutineOwnerInputKind,
}

/// Roots of native stores may depend on the agent's environment.
type StoreRoot = Arc<dyn Fn() -> PathBuf + Send + Sync>;

fn executor() -> tokio::runtime::Handle {
    #[cfg(any(test, feature = "test-support"))]
    return tokio::runtime::Handle::try_current().unwrap_or_else(|_| test_executor());

    #[cfg(not(any(test, feature = "test-support")))]
    tokio::runtime::Handle::current()
}

/// Synchronous catalogue readers run on the runtime's blocking pool.
fn block_on_io<F: std::future::Future>(future: F) -> F::Output {
    executor().block_on(future)
}

#[cfg(any(test, feature = "test-support"))]
fn test_executor() -> tokio::runtime::Handle {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
        })
        .handle()
        .clone()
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

/// A known branch remains addressable even when its replay failed.
#[derive(Debug, Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ForkedSession {
    Opened {
        session_id: String,
        session: SessionKey,
    },
    LoadFailed {
        session_id: String,
    },
    HistoryMismatch {
        session_id: String,
    },
    Refused,
    Unknown,
}

/// Only opt-in clients use this stream object. Old servers only know a
/// bare SessionKey and must never interpret a child request as a root.
#[derive(serde::Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityTarget {
    pub session: SessionKey,
    pub assignment: Option<String>,
}

impl ActivityTarget {
    pub fn object(&self) -> String {
        format!(
            "delegation:{}",
            serde_json::to_string(self).expect("string fields")
        )
    }

    pub fn parse(object: &str) -> Result<Option<Self>, RuntimeError> {
        object
            .strip_prefix("delegation:")
            .map(|raw| serde_json::from_str(raw).map_err(|_| RuntimeError::AddressDenied))
            .transpose()
    }
}

operations! {
    capability AgentSessions;

    trait AgentRuntimeOperations {
        EnableDelegation => agent_runtime_enable_delegation()
          -> (), AppError; Host, Subscription; |_p| Address::Host;
          @channel [];
        Subscribe => agent_runtime_subscribe(session: SessionKey)
          -> u64, RuntimeError; Host, Subscription; |_p| Address::Host;
          @stream positioned;
        Unsubscribe => agent_runtime_unsubscribe(subscription: u64)
          -> (), AppError; Host, Subscription; |_p| Address::Host;
          @stream positioned;
        Detail => agent_runtime_detail(session: SessionKey, item_id: String, project_path: Option<String>)
          -> DetailOutcome, AppError; Project, Read; |p| p.project_path.as_deref().map_or(Address::Host, Address::Project);
          @channel ["projectPath" => project_path];
        Media => agent_runtime_media(session: SessionKey, item_id: String, segment_id: String, project_path: Option<String>)
          -> MediaOutcome, AppError; Project, Read; |p| p.project_path.as_deref().map_or(Address::Host, Address::Project);
          @channel ["projectPath" => project_path];
        ChildDetail => agent_runtime_child_detail(session: SessionKey, assignment: String, item_id: String, project_path: Option<String>)
          -> DetailOutcome, AppError; Project, Read; |p| p.project_path.as_deref().map_or(Address::Host, Address::Project);
          @channel ["projectPath" => project_path];
        ChildMedia => agent_runtime_child_media(session: SessionKey, assignment: String, item_id: String, segment_id: String, project_path: Option<String>)
          -> MediaOutcome, AppError; Project, Read; |p| p.project_path.as_deref().map_or(Address::Host, Address::Project);
          @channel ["projectPath" => project_path];
        ChildCancel => agent_runtime_child_cancel(session: SessionKey, assignment: String, child: String, project_path: Option<String>)
          -> bool, AppError; Project, Change; |p| p.project_path.as_deref().map_or(Address::Host, Address::Project);
          @channel ["projectPath" => project_path];
        ForkSession => agent_runtime_fork_session(project_path: String, session: SessionKey, item_id: String, seq: u64, fork_epoch: String)
          -> ForkedSession, RuntimeError; Project, Create; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        Queue => agent_runtime_queue(session: SessionKey, request: queue::Request, project_path: String)
          -> queue::Reply, RuntimeError; Project, Create; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        QueueSnapshot => agent_runtime_queue_snapshot(session: SessionKey, project_path: String)
          -> queue::Snapshot, RuntimeError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        Prompt => agent_runtime_prompt(session: SessionKey, prompt: Vec<PromptPart>, mark: Option<TurnMark>, project_path: Option<String>)
          -> String, RuntimeError; Project, Create; |p| p.project_path.as_deref().map_or(Address::Host, Address::Project);
          @channel ["projectPath" => project_path];
        SetSetting => agent_runtime_set_setting(session: SessionKey, value: SettingValue, project_path: Option<String>)
          -> (), AppError; Project, Change; |p| p.project_path.as_deref().map_or(Address::Host, Address::Project);
          @channel ["projectPath" => project_path];
        Cancel => agent_runtime_cancel(session: SessionKey, project_path: Option<String>)
          -> (), AppError; Project, Change; |p| p.project_path.as_deref().map_or(Address::Host, Address::Project);
          @channel ["projectPath" => project_path];
        Answer => agent_runtime_answer(session: SessionKey, interaction: String, answer: InteractionAnswer, project_path: Option<String>)
          -> AnswerOutcome, AppError; Project, Change; |p| p.project_path.as_deref().map_or(Address::Host, Address::Project);
          @channel ["projectPath" => project_path];
        Check => agent_runtime_check(agent: String)
          -> AgentCheck, AppError; Host, Read; |_p| Address::Host;
          @channel [];
        HoldDraft => agent_runtime_hold_draft(agent: String, cwd: PathBuf, project_path: Option<String>)
          -> DraftAgent, AppError; Space, Subscription; |p| Address::AgentWorkdir(&p.cwd);
          @channel ["cwd" => space_path, "projectPath" => project_path];
        LastDeclarations => agent_runtime_last_declarations(agent: String)
          -> Vec<AgentDeclaration>, AppError; Host, Read; |_p| Address::Host;
          @channel [];
        ReleaseDraft => agent_runtime_release_draft(hold: u64)
          -> (), AppError; Host, Subscription; |_p| Address::Host;
          @channel [];
        StartSession => agent_runtime_start_session(agent: String, cwd: PathBuf, settings: Vec<SettingValue>,
          prompt: Vec<PromptPart>, hold: Option<u64>, mark: Option<TurnMark>, project_path: Option<String>)
          -> StartedSession, RuntimeError; Space, Create; |p| Address::AgentWorkdir(&p.cwd);
          @channel ["cwd" => space_path, "projectPath" => project_path];
        OpenSession => agent_runtime_open_session(project_path: String, session_id: String,
          intent: OpenIntent, settings: Vec<SettingValue>)
          -> SessionOpening, AppError; Project, Change; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        ReleaseSession => agent_runtime_release_session(session: SessionKey, project_path: Option<String>)
          -> (), AppError; Project, Change; |p| p.project_path.as_deref().map_or(Address::Host, Address::Project);
          @channel ["projectPath" => project_path];
    }

    trait AgentSessionsOperations {
        Reenter => agent_sessions_reenter(project_path: String, session_id: String)
          -> AgentSessionReentryResult, AppError; Project, Create; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        RegisterTerminal => terminal_register_agent_session(project_path: String, pty_id: String, agent_session_id: String)
          -> (), AppError; Project, Change; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        List => agent_sessions_list(project_path: String)
          -> AgentSessionsListResult, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        ListSaved => agent_sessions_list_saved(project_path: String)
          -> AgentSessionsListResult, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        Refresh => agent_sessions_refresh(project_path: String, routine_target: Option<RoutineCatalogTarget>)
          -> AgentSessionsListResult, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
          @call_context context;
        HoldCatalog => agent_sessions_hold_catalog()
          -> u64, AppError; Host, Subscription; |_p| Address::Host;
          @channel [];
        RaiseCatalog => agent_sessions_raise_catalog()
          -> (), AppError; Host, Subscription; |_p| Address::Host;
          @channel [];
        ReleaseCatalog => agent_sessions_release_catalog(hold: u64)
          -> (), AppError; Host, Subscription; |_p| Address::Host;
          @channel [];
        HotStatus => agent_sessions_hot_status(project_path: String, session_ids: Vec<String>)
          -> AgentSessionsHotStatusResult, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
    }
}
