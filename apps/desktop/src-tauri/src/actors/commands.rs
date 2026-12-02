//! Desktop placement of the shared Actor owner.
use crate::{AppError, git::GitState, runtime::LocalRuntime};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use svode_core::actors::resolver::ActorCatalogState;
use svode_core::git::{
    access::RepositoryAccessState, autocommit::AutocommitService, state::GitRuntime,
};
use svode_runtime::actors::host::ActorHost;
use tauri::Manager;

impl ActorHost for LocalRuntime<'_> {
    fn actor_git(&self) -> &GitRuntime {
        self.app.state::<GitState>().inner().runtime().as_ref()
    }
    fn actor_catalog(&self) -> &ActorCatalogState {
        self.app.state::<ActorCatalogState>().inner()
    }
    fn actor_access(&self) -> &RepositoryAccessState {
        self.app
            .state::<crate::git::access::RepositoryAccessState>()
            .inner()
            .core()
    }
    fn actor_autocommit(&self) -> &AutocommitService {
        self.app.state::<Arc<AutocommitService>>().inner().as_ref()
    }
    fn access_store_path(&self) -> Result<PathBuf, AppError> {
        crate::git::access::access_store_path(self.app)
    }
    fn emit_actor_published(&self, repository: &Path, generation: u64) {
        super::emit_published(self.app, repository, generation);
    }
    fn emit_agent_actor_invalidation(&self, project: &Path, owner: &Path) {
        crate::agent_actors::commands::emit_catalog_invalidation(self.app, project, owner);
    }
    fn person_renamed(&self, project: &Path, space: &Path, from: &str, to: &str) {
        crate::navigation::person_renamed(self.app, project, space, from, to);
    }
}
