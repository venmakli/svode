//! Shared Context projection and snapshot-scoped skill reading.
use std::ffi::OsStr;
use std::path::PathBuf;

use svode_agents::environment::LoginEnvironment;
use svode_agents::host::AgentSetupHost;
use svode_core::agent_context::model::{AgentContextSnapshot, MarkdownPreview};
use svode_core::agent_context::scanner;
use svode_core::agent_context::scanner::skill_files::{self, SkillFilesBranch};

use crate::agent_context::{AgentContextOperations, ContextProjection, state::AgentContextState};
use crate::agent_sessions::operations_host::AgentHost;
use crate::error::AppError;

pub trait ContextHost: AgentHost {
    fn context(&self) -> &AgentContextState;
    fn context_handle_epoch(&self, _project: &str) -> Option<u64> {
        Some(0)
    }
    fn publish_context_handles(&self, _snapshot: &AgentContextSnapshot, _epoch: u64) {}
    fn context_source_admission(
        &self,
        project: &std::path::Path,
        target: &std::path::Path,
        item_id: &str,
    ) -> Option<crate::agent_context::state::SkillReadAdmission>;
    fn admits_context_handle(&self, _item_id: &str) -> bool {
        true
    }
}

impl<T: ContextHost + Sync> AgentContextOperations for T {
    async fn agent_context_get_items(
        &self,
        project_path: String,
        space_path: String,
    ) -> Result<ContextProjection, AppError> {
        let epoch = self.context_handle_epoch(&project_path);
        let state = self.context();
        let agents = self.setup();
        let snapshot = discover_and_publish(state, agents, project_path, space_path).await?;
        if let Some(epoch) = epoch {
            self.publish_context_handles(&snapshot, epoch);
        }
        let identity = self.identity_host().identity();
        Ok(ContextProjection {
            snapshot,
            machine_id: identity.machine.id,
            participant_id: identity.owner().participant_id,
        })
    }

    async fn agent_context_refresh_items(
        &self,
        project_path: String,
        space_path: String,
    ) -> Result<ContextProjection, AppError> {
        let epoch = self.context_handle_epoch(&project_path);
        let state = self.context();
        let agents = self.setup();
        let snapshot = discover_and_publish(state, agents, project_path, space_path).await?;
        if let Some(epoch) = epoch {
            self.publish_context_handles(&snapshot, epoch);
        }
        let identity = self.identity_host().identity();
        Ok(ContextProjection {
            snapshot,
            machine_id: identity.machine.id,
            participant_id: identity.owner().participant_id,
        })
    }

    /// The supported files directly inside `path` of a skill folder; `path` is
    /// empty for the folder itself. Only a skill of a published snapshot is read.
    async fn agent_context_list_skill_files(
        &self,
        item_id: String,
        path: String,
    ) -> Result<SkillFilesBranch, AppError> {
        let state = self.context();
        if !self.admits_context_handle(&item_id) {
            return Err(AppError::PathNotAccessible(
                "Context handle was not issued to this connection".into(),
            ));
        }
        let directory = skill_directory(state, &item_id)?;
        tokio::task::spawn_blocking(move || skill_files::list_skill_files(&directory, &path))
            .await
            .map_err(|error| AppError::General(format!("skill files task failed: {error}")))?
            .map_err(AppError::from)
    }

    /// The text of a Markdown file of a skill, read within its folder.
    async fn agent_context_read_skill_file(
        &self,
        item_id: String,
        path: String,
    ) -> Result<MarkdownPreview, AppError> {
        let state = self.context();
        if !self.admits_context_handle(&item_id) {
            return Err(AppError::PathNotAccessible(
                "Context handle was not issued to this connection".into(),
            ));
        }
        let directory = skill_directory(state, &item_id)?;
        tokio::task::spawn_blocking(move || skill_files::read_skill_markdown(&directory, &path))
            .await
            .map_err(|error| AppError::General(format!("skill file task failed: {error}")))?
            .map_err(AppError::from)
    }
}

fn skill_directory(state: &AgentContextState, item_id: &str) -> Result<PathBuf, AppError> {
    state.skill_directory(item_id).ok_or_else(|| {
        AppError::PathNotAccessible(format!("{item_id} is not a skill of the Context"))
    })
}

/// The agents enabled in Providers are the scan's input: sources outside the
/// target's repository boundary are read only for them. The client homes
/// come from the login shell environment the agents run in (Stage 10 `03`
/// A1), else from the app's.
async fn discover_and_publish(
    state: &AgentContextState,
    agents: &AgentSetupHost,
    project_path: String,
    space_path: String,
) -> Result<AgentContextSnapshot, AppError> {
    let login = LoginEnvironment::session().get().await;
    let environment =
        svode_core::agent_adapters::source_registry_environment(|name| match &login {
            Some(login) => login.get(name).map(OsStr::to_os_string),
            None => std::env::var_os(name),
        })?;
    let enabled_agents = agents.enabled_agents().await;
    let project_path = PathBuf::from(project_path);
    let space_path = PathBuf::from(space_path);
    let content = tokio::task::spawn_blocking(move || {
        scanner::scan(&project_path, &space_path, &environment, &enabled_agents)
    })
    .await
    .map_err(|error| AppError::General(format!("agent context scan task failed: {error}")))??;
    let key = format!("{}\0{}", content.project_root, content.target_root);
    state.publish(key, content)
}
