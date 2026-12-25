use std::path::{Path, PathBuf};
use std::sync::Arc;

use svode_agents::SettingValue;
use svode_agents::host::AgentSetupHost;
use svode_agents::host::session_types::{OpenIntent, SessionOpening};
use svode_agents::host::sessions::{AgentClientId, AgentSessionHost};
use svode_agents::identity::SessionKey;
use svode_core::agent_adapters::AgentId;
use tokio::runtime::Handle;

use super::StoreRoot;
use super::acp_list::{self, AcpListSources};
use super::cache::CatalogSnapshots;
use super::native_catalog::{CatalogRoots, NativeCatalogSources, cursor_chats, cursor_ide};
use super::native_status::hermes;
use super::native_status::{self, NativeStatusReader};
use super::origins::SessionOrigins;
use super::terminal_outcomes::SavedTerminalOutcomes;

use super::catalog::{AgentSessionsHotStatusResult, AgentSessionsListResult};
use super::refresh::{AgentSessionsReadCoordinator, AgentSessionsReadKind};
use super::terminal_evidence::{AgentTerminalSurface, CurrentPtySession, LivePtyProcesses};
use super::{chat, read_model, scope, terminal_agents, terminal_sessions};
use crate::error::AppError;
use crate::identity::RuntimeHost;

/// The Sessions catalogue: each agent's ACP list, the native catalogue
/// sources of agents that list their sessions from their store, the lists
/// saved per project for the time before a source is read, the outcomes of
/// Svode terminals saved per project, and the native status reader of the
/// listed sessions.
#[derive(Clone)]
pub struct AgentSessionCatalog {
    pub(super) home_dir: PathBuf,
    reads: AgentSessionsReadCoordinator,
    pub(super) origins: Option<SessionOrigins>,
    pub(super) acp_lists: Arc<AcpListSources>,
    pub(super) native_catalogs: Arc<NativeCatalogSources>,
    pub(super) snapshots: Arc<CatalogSnapshots>,
    pub(super) terminal_outcomes: Arc<SavedTerminalOutcomes>,
    pub(super) native_status: Arc<NativeStatusReader>,
}

impl AgentSessionCatalog {
    /// The stores of this device: `HERMES_HOME` and, on Windows,
    /// `LOCALAPPDATA` of the agent's environment place the Hermes home,
    /// `CURSOR_CONFIG_DIR` and `XDG_CONFIG_HOME` the Cursor CLI config
    /// directory, `APPDATA` and `XDG_CONFIG_HOME` the app data of the Cursor
    /// IDE, found when a store is read.
    pub fn new() -> Self {
        let home_dir = default_home_dir();
        let home = home_dir.clone();
        let hermes_home: StoreRoot =
            Arc::new(move || hermes::store_root(&home, native_status::agent_variable));
        let home = home_dir.clone();
        let cursor_config: StoreRoot =
            Arc::new(move || cursor_chats::config_dir(&home, native_status::agent_variable));
        let home = home_dir.clone();
        let cursor_app_data: StoreRoot =
            Arc::new(move || cursor_ide::app_data_dir(&home, native_status::agent_variable));
        Self::with_stores(
            home_dir,
            CatalogRoots {
                hermes_home,
                cursor_config,
                cursor_app_data,
            },
        )
    }

    /// The stores under `home_dir` alone.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn with_home(home_dir: PathBuf) -> Self {
        let (hermes, cursor) = (home_dir.join(".hermes"), home_dir.join(".cursor"));
        let cursor_ide = cursor_ide::app_data_dir(&home_dir, |_| None);
        Self::with_stores(
            home_dir,
            CatalogRoots {
                hermes_home: Arc::new(move || hermes.clone()),
                cursor_config: Arc::new(move || cursor.clone()),
                cursor_app_data: Arc::new(move || cursor_ide.clone()),
            },
        )
    }

    fn with_stores(home_dir: PathBuf, roots: CatalogRoots) -> Self {
        Self {
            native_status: Arc::new(NativeStatusReader::with_stores(
                home_dir.clone(),
                roots.hermes_home.clone(),
            )),
            native_catalogs: Arc::new(NativeCatalogSources::new(roots)),
            home_dir,
            reads: AgentSessionsReadCoordinator::default(),
            origins: None,
            acp_lists: Arc::new(AcpListSources::default()),
            snapshots: Arc::new(CatalogSnapshots::default()),
            terminal_outcomes: Arc::new(SavedTerminalOutcomes::default()),
        }
    }
}

impl Default for AgentSessionCatalog {
    fn default() -> Self {
        Self::new()
    }
}

fn default_home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The placement can supply observations for its managed terminals. The
/// catalogue decides which session a terminal follows, and the placement
/// applies that decision to its own terminals and writer slots.
pub trait CatalogTerminals: Send + Sync {
    fn list_agent_surfaces(&self) -> Result<Vec<AgentTerminalSurface>, AppError>;
    fn live_pty_processes(&self) -> Result<Vec<LivePtyProcesses>, AppError>;
    fn follow_current_sessions(&self, current: &[CurrentPtySession]) -> Result<(), AppError>;
}

impl AgentSessionCatalog {
    /// Project the catalogue of this runtime's authenticated local owner.
    pub fn for_host(&self, host: &RuntimeHost) -> Self {
        Self {
            origins: Some(SessionOrigins::for_host(host)),
            ..self.clone()
        }
    }

    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    /// Follow changes from the same ACP runtime the placement uses for chat.
    pub fn follow_acp_changes(&self, executor: &Handle, agents: &AgentSessionHost) {
        executor.spawn(acp_list::follow_catalog_changes(
            self.acp_lists.clone(),
            agents.runtime().clone(),
        ));
    }

    pub fn remember_agent(&self, agent: &str) {
        self.acp_lists.remember(agent);
    }

    pub fn forget_agent(&self, agent: &str) {
        self.acp_lists.forget(agent);
    }

    pub fn hold(
        &self,
        agents: &Arc<AgentSessionHost>,
        client: AgentClientId,
    ) -> Result<u64, AppError> {
        let hold = agents.hold_catalog(client)?;
        self.raise(agents);
        Ok(hold)
    }

    /// Only an explicit lifecycle boundary raises missing catalogue
    /// connections. Reading a list only refreshes already opened ones.
    pub fn raise(&self, agents: &Arc<AgentSessionHost>) {
        self.acp_lists.raise(agents, agents.runtime());
    }

    pub async fn list(
        &self,
        project: PathBuf,
        agents: &Arc<AgentSessionHost>,
        setup: &AgentSetupHost,
        terminals: Option<Arc<dyn CatalogTerminals>>,
    ) -> Result<AgentSessionsListResult, AppError> {
        self.read_discovered(
            project,
            agents,
            setup,
            terminals,
            AgentSessionsReadKind::Discovery,
        )
        .await
    }

    pub async fn refresh(
        &self,
        project: PathBuf,
        agents: &Arc<AgentSessionHost>,
        setup: &AgentSetupHost,
        terminals: Option<Arc<dyn CatalogTerminals>>,
    ) -> Result<AgentSessionsListResult, AppError> {
        self.read_discovered(
            project,
            agents,
            setup,
            terminals,
            AgentSessionsReadKind::FullRefresh,
        )
        .await
    }

    pub(super) async fn require_routine_origin(
        &self,
        project: &Path,
        space_id: Option<&str>,
        key: &SessionKey,
    ) -> Result<(), AppError> {
        let denied = || AppError::RuntimeCapabilityUnavailable;
        let origins = self.origins.clone().ok_or_else(denied)?;
        let project = project.to_owned();
        let space_id = space_id.map(str::to_owned);
        let key = key.clone();
        run_blocking(move || {
            let project_id = origins.project_id(&project)?.ok_or_else(denied)?;
            let origin = origins.lookup(&key)?.ok_or_else(denied)?;
            if origin.project_id != project_id || origin.space_id != space_id {
                return Err(denied());
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn refresh_routine_target(
        &self,
        project: &Path,
        key: &SessionKey,
        agents: &Arc<AgentSessionHost>,
        terminals: Option<Arc<dyn CatalogTerminals>>,
    ) -> Result<AgentSessionsListResult, AppError> {
        let denied = || AppError::RuntimeCapabilityUnavailable;
        let agent = AgentId::parse(&key.agent).map_err(|_| denied())?;
        let expected = super::catalog_session_id(&agent, key);
        let mut result = self
            .list_saved(project.to_owned(), agents, terminals.clone())
            .await?;
        if !result
            .sessions
            .iter()
            .any(|session| session.is_addressed_by(&expected))
        {
            let _lease = agents
                .acquire_catalog_read(&key.agent)
                .await?
                .ok_or_else(denied)?;
            self.acp_lists.add_folders(scope::project_folders(project));
            let reads = self.acp_lists.refresh_agent(agents.runtime(), &key.agent);
            if reads.is_empty() {
                self.acp_lists.finish_current_read(&key.agent).await;
            }
            for read in reads {
                read.await
                    .map_err(|error| AppError::General(error.to_string()))?;
            }
            result = self
                .list_saved(project.to_owned(), agents, terminals)
                .await?;
        }
        // Unavailable, partial and concurrent catalogue reads do not prove
        // absence. Only return the exact proved target to this explicit read.
        result
            .sessions
            .retain(|session| session.is_addressed_by(&expected));
        if result.sessions.len() != 1 {
            return Err(denied());
        }
        Ok(result)
    }

    async fn read_discovered(
        &self,
        project: PathBuf,
        agents: &Arc<AgentSessionHost>,
        setup: &AgentSetupHost,
        terminals: Option<Arc<dyn CatalogTerminals>>,
        kind: AgentSessionsReadKind,
    ) -> Result<AgentSessionsListResult, AppError> {
        self.acp_lists.add_folders(scope::project_folders(&project));
        self.acp_lists.refresh(agents.runtime());
        self.native_catalogs
            .refresh(&setup.native_catalog_agents().await);

        let state = self.clone();
        let agents = agents.clone();
        let project_path = project.to_string_lossy().into_owned();
        self.reads
            .run(project_path.clone(), kind, kind.operation(), move || {
                let observed = state.follow_terminals(terminals.as_deref(), &agents);
                let mut result = read_model::list_sessions(
                    &state,
                    project_path,
                    terminal_surfaces(terminals.as_deref())?,
                    agents.runtime().sessions(),
                )?;
                result.agent_terminals_without_session =
                    terminal_agents::without_session(&project, &observed, &result.sessions);
                Ok(result)
            })
            .await
    }

    /// Read the lists the process already holds or saved before startup,
    /// without raising connections, refreshing sources or saving snapshots.
    pub async fn list_saved(
        &self,
        project: PathBuf,
        agents: &AgentSessionHost,
        terminals: Option<Arc<dyn CatalogTerminals>>,
    ) -> Result<AgentSessionsListResult, AppError> {
        let state = self.clone();
        let runtime = agents.runtime().clone();
        let project = project.to_string_lossy().into_owned();
        self.reads
            .run(
                project.clone(),
                AgentSessionsReadKind::Saved,
                AgentSessionsReadKind::Saved.operation(),
                move || {
                    read_model::list_saved_sessions(
                        &state,
                        project,
                        terminal_surfaces(terminals.as_deref())?,
                        runtime.sessions(),
                    )
                },
            )
            .await
    }

    /// Read-only proof for a historical session predating durable origins.
    /// Use the existing exact catalogue projection, without starting a
    /// provider, refreshing source caches or writing a new origin.
    pub(crate) async fn legacy_source_session(
        &self,
        project: PathBuf,
        key: svode_agents::identity::SessionKey,
        runtime: svode_agents::AgentRuntime,
        terminals: Option<Arc<dyn CatalogTerminals>>,
        owner: super::CatalogOwner,
    ) -> Result<bool, AppError> {
        let state = self.clone();
        run_blocking(move || {
            if state
                .origins
                .as_ref()
                .is_none_or(|origins| origins.owner != owner)
            {
                return Ok(false);
            }
            let mut list = read_model::list_saved_sessions(
                &state,
                project.to_string_lossy().into_owned(),
                terminal_surfaces(terminals.as_deref())?,
                runtime.sessions(),
            )?;
            list.owner = Some(super::operations_host::project_owner_rows(
                owner,
                &mut list.sessions,
            ));
            Ok(list.owner == Some(owner)
                && list
                    .sessions
                    .iter()
                    .filter(|row| {
                        row.owner == Some(owner)
                            && row.capabilities.can_open_in_chat
                            && super::types::catalog_session_key(row).as_ref() == Some(&key)
                    })
                    .count()
                    == 1)
        })
        .await
    }

    pub async fn hot_status(
        &self,
        project: PathBuf,
        session_ids: Vec<String>,
        agents: &Arc<AgentSessionHost>,
        terminals: Option<Arc<dyn CatalogTerminals>>,
    ) -> Result<AgentSessionsHotStatusResult, AppError> {
        let state = self.clone();
        let agents = agents.clone();
        run_blocking(move || {
            state.follow_terminals(terminals.as_deref(), &agents);
            read_model::hot_status(
                &state,
                project.to_string_lossy().into_owned(),
                session_ids,
                terminal_surfaces(terminals.as_deref())?,
                agents.runtime().sessions(),
            )
        })
        .await
    }

    pub async fn open_chat(
        &self,
        client: AgentClientId,
        project_path: String,
        session_id: String,
        intent: OpenIntent,
        settings: Vec<SettingValue>,
        agents: &AgentSessionHost,
        terminals: Option<Arc<dyn CatalogTerminals>>,
    ) -> Result<SessionOpening, AppError> {
        let target = self
            .read_chat_target(project_path, session_id, intent, agents, terminals, None)
            .await?;
        let Some((target, native)) = target else {
            return Ok(SessionOpening::Unsupported);
        };
        Ok(agents
            .open_for_client(
                Some(client),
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

    // The same native/catalogue selection feeds the ordinary read/attach
    // and the prepared continuation. A catalogue target is never Work
    // authority; its caller must validate the actual admitted physical source.
    pub(super) async fn read_chat_target(
        &self,
        project_path: String,
        session_id: String,
        intent: OpenIntent,
        agents: &AgentSessionHost,
        terminals: Option<Arc<dyn CatalogTerminals>>,
        exclude_writer: Option<&svode_agents::identity::SessionKey>,
    ) -> Result<
        Option<(
            chat::ChatTarget,
            Option<svode_agents::native_settings::NativeSessionSettings>,
        )>,
        AppError,
    > {
        let state = self.clone();
        let mut sessions = agents.runtime().sessions();
        if let Some(key) = exclude_writer {
            // The prepared host separately owns the exact writer. Do not
            // overlay its managed projection onto native/terminal facts:
            // that would hide newly observed external activity during
            // an awaited load/retirement. Ordinary chat is unchanged.
            sessions.retain(|session| &session.key != key);
        }
        run_blocking(move || {
            let target = chat::chat_target(
                &state,
                project_path,
                &session_id,
                terminal_surfaces(terminals.as_deref())?,
                sessions,
            )?;
            Ok(target.map(|target| {
                // Reading shows the values attaching would take from the
                // session's own last turn (DF-171 R2).
                let native = (intent == OpenIntent::Read)
                    .then(|| chat::native_session_settings(&state, &target))
                    .flatten();
                (target, native)
            }))
        })
        .await
    }

    /// The existing catalogue read used to choose a local re-entry action.
    /// Call from the runtime's blocking pool before attempting the PTY action.
    pub fn list_for_reentry(
        &self,
        project_path: String,
        terminals: Vec<AgentTerminalSurface>,
    ) -> Result<AgentSessionsListResult, AppError> {
        read_model::list_sessions(self, project_path, terminals, Vec::new())
    }

    fn follow_terminals(
        &self,
        terminals: Option<&dyn CatalogTerminals>,
        agents: &Arc<AgentSessionHost>,
    ) -> Vec<terminal_agents::AgentTerminal> {
        let Some(terminals) = terminals else {
            return Vec::new();
        };
        let ptys = terminal_sessions::follow_terminal_sessions(self, terminals);
        let terminals = terminal_agents::agent_terminals(&ptys);
        terminal_agents::hold_catalogs(&self.acp_lists, agents, agents.runtime(), &terminals);
        terminals
    }
}

fn terminal_surfaces(
    terminals: Option<&dyn CatalogTerminals>,
) -> Result<Vec<AgentTerminalSurface>, AppError> {
    match terminals {
        Some(terminals) => terminals.list_agent_surfaces(),
        None => Ok(Vec::new()),
    }
}

async fn run_blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| AppError::General(format!("Agent sessions task failed: {error}")))?
}

#[cfg(test)]
mod tests {
    use svode_agents::{
        AgentRuntimeError,
        catalog::{ListedSession, SessionList},
        identity::SessionKey,
    };

    use super::*;
    use crate::agent_sessions::catalog::{
        AgentSession, AgentSessionsCacheMode, AgentSessionsListStatus,
    };

    #[tokio::test]
    async fn catalogue_entrypoints_share_rows_and_actions_when_a_source_degrades() {
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        std::fs::create_dir_all(project.join(".svode")).unwrap();
        std::fs::write(project.join(".svode/config.json"), r#"{"name":"Project"}"#).unwrap();
        let home = fixture.path().join("home");
        let setup =
            AgentSetupHost::new(&fixture.path().join("data"), fixture.path().join("config"));
        for agent in svode_core::agent_adapters::AgentAdapterKind::ALL {
            setup.set_choice(agent.as_str(), false).unwrap();
        }
        let agents = Arc::new(AgentSessionHost::for_installation(
            &fixture.path().join("data"),
            setup.clone(),
            Handle::current(),
        ));
        let catalog = AgentSessionCatalog::with_home(home.clone());

        let entry = ListedSession {
            key: SessionKey::from_acp("codex", "catalog-test", true),
            cwd: project.clone(),
            title: Some("Session".into()),
            updated_at: Some("2026-09-30T10:00:00Z".into()),
        };
        let apply = |truncated| {
            catalog.acp_lists.apply(
                "codex",
                Ok(SessionList {
                    sessions: vec![entry.clone()],
                    truncated,
                    skipped: 0,
                }),
                1,
            );
        };
        apply(false);
        let fresh = catalog
            .list(project.clone(), &agents, &setup, None)
            .await
            .unwrap();
        let session = &fresh.sessions[0];
        assert_eq!(fresh.status, AgentSessionsListStatus::Ok);
        assert!(session.capabilities.can_open_in_chat);

        apply(true);
        let partial = catalog
            .refresh(project.clone(), &agents, &setup, None)
            .await
            .unwrap();
        assert!(
            partial
                .sources
                .iter()
                .flat_map(|source| &source.diagnostics)
                .any(|diagnostic| { diagnostic.code == "acp-list-truncated" })
        );
        assert_same_row(session, &partial.sessions[0]);

        catalog
            .acp_lists
            .apply("codex", Err(AgentRuntimeError::Timeout), 1);
        let stale = catalog
            .refresh(project.clone(), &agents, &setup, None)
            .await
            .unwrap();
        assert_eq!(stale.status, AgentSessionsListStatus::Partial);
        assert_same_row(session, &stale.sessions[0]);

        let restarted = AgentSessionCatalog::with_home(home);
        let saved = restarted
            .list_saved(project.clone(), &agents, None)
            .await
            .unwrap();
        assert_eq!(saved.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
        assert_same_row(session, &saved.sessions[0]);
        let hot = restarted
            .hot_status(project, vec![session.id.clone()], &agents, None)
            .await
            .unwrap();
        assert_same_row(session, &hot.sessions[0]);
    }

    fn assert_same_row(actual: &AgentSession, expected: &AgentSession) {
        assert_eq!(actual.id, expected.id);
        assert_eq!(actual.status, expected.status);
        assert_eq!(
            serde_json::to_value(&actual.capabilities).unwrap(),
            serde_json::to_value(&expected.capabilities).unwrap(),
        );
    }
}
