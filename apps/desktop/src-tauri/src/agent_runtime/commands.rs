//! Desktop effects for the shared agent session operations.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use svode_agents::host::AgentSetupHost;
use svode_agents::host::sessions::{AgentClientId, AgentSessionHost};
use svode_agents::identity::SessionKey;
use svode_agents::turns::{TurnHold, TurnMark};
use svode_runtime::agent_sessions::catalog::AgentSession;
use svode_runtime::agent_sessions::operations_host::AgentHost;
use svode_runtime::agent_sessions::{AgentSessionCatalog, CatalogTerminals};
use svode_runtime::identity::RuntimeHost;
use svode_runtime::stream::Stream;
use tauri::Manager;

use super::WebviewClients;
use crate::error::AppError;
use crate::runtime::LocalRuntime;

impl svode_runtime::device_agents::host::DeviceAgentHost for LocalRuntime<'_> {
    fn publish_device_agent_signal(&self, signal: svode_runtime::signals::DeviceAgentSignal) {
        self.app
            .state::<crate::runtime::RuntimeSignals>()
            .publish(&svode_runtime::signals::Signal::DeviceAgents(signal));
    }
}

impl AgentHost for LocalRuntime<'_> {
    fn identity_host(&self) -> &RuntimeHost {
        self.host
    }

    fn sessions(&self) -> &Arc<AgentSessionHost> {
        self.app.state::<Arc<AgentSessionHost>>().inner()
    }

    fn setup(&self) -> &AgentSetupHost {
        self.app.state::<AgentSetupHost>().inner()
    }

    fn session_catalog(&self) -> AgentSessionCatalog {
        self.app.state::<AgentSessionCatalog>().for_host(self.host)
    }

    fn catalog_terminals(&self) -> Option<Arc<dyn CatalogTerminals>> {
        Some(Arc::new(
            self.app
                .state::<svode_runtime::terminal::TerminalManager>()
                .inner()
                .clone(),
        ))
    }

    fn agent_client(&self) -> AgentClientId {
        self.app
            .state::<WebviewClients>()
            .client(self.sessions(), self.webview_label)
    }

    fn activity_stream(&self) -> Option<Stream> {
        self.stream.clone()
    }

    async fn claim_turn(
        &self,
        cwd: &Path,
        _project: Option<&Path>,
        _agent: &str,
        _session: Option<&SessionKey>,
    ) -> Result<Option<TurnHold>, AppError> {
        let claim = crate::project_runtime::claim_workdir(self.app, cwd).await?;
        Ok(crate::project_runtime::turn_hold(claim))
    }

    async fn prepare_turn(&self, cwd: &Path, mark: Option<TurnMark>) -> Result<(), AppError> {
        Ok(crate::git::delivery::service(self.app)
            .prepare_turn(cwd, mark)
            .await?)
    }

    async fn repair_catalog_scope(&self, root: &Path) {
        crate::git::delivery::repair_scope_best_effort(self.app, root, root).await;
    }

    fn observe_session_rows(&self, sessions: &[AgentSession]) {
        crate::git::delivery::service(self.app).observe_terminal_sessions(
            self.app
                .state::<svode_runtime::terminal::TerminalManager>()
                .inner(),
            sessions,
        );
    }
    async fn begin_terminal_resume(
        &self,
        cwd: &Path,
        pty_id: &str,
        baseline_activity: &str,
    ) -> Result<(), AppError> {
        Ok(crate::git::delivery::service(self.app)
            .begin_terminal_resume(cwd, pty_id, baseline_activity)
            .await?)
    }
    fn terminal_resume_command_delivered(&self, pty_id: &str) {
        crate::git::delivery::service(self.app).terminal_resume_command_delivered(pty_id);
    }
    fn end_terminal_resume(&self, pty_id: &str) {
        crate::git::delivery::service(self.app).observe_terminal(pty_id, None);
    }

    async fn session_project(
        &self,
        _cwd: &Path,
        _project: Option<&Path>,
    ) -> Result<Option<PathBuf>, AppError> {
        let id = self
            .app
            .state::<crate::app_windows::AppWindowState>()
            .bound_project_id(self.window_label);
        match id {
            Some(id) => Ok(Some(PathBuf::from(self.registered_project(id).await?.path))),
            None => Ok(None),
        }
    }

    async fn authorize_session(
        &self,
        _session: &SessionKey,
        _project: Option<&str>,
    ) -> Result<(), AppError> {
        Ok(())
    }
}
