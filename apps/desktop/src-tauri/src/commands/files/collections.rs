//! Embedded Actor candidate operations (Stage 12 3.6e).
use crate::actors::ActorCandidate;
use crate::error::AppError;
use crate::git::{GitState, require_cli};
use crate::properties::read;
use crate::runtime::LocalRuntime;
use std::path::Path;
use svode_runtime::actors::ActorCandidateOperations;
use tauri::Manager;
impl ActorCandidateOperations for LocalRuntime<'_> {
    async fn list_actors(
        &self,
        space_path: String,
        all_time: Option<bool>,
    ) -> Result<Vec<ActorCandidate>, AppError> {
        let git_state = self.app.state::<GitState>();
        let actor_catalog = self.app.state::<crate::actors::ActorCatalogState>();
        let cli = require_cli(&git_state)?;
        read::actors(
            &actor_catalog,
            &cli,
            Path::new(&space_path),
            all_time.unwrap_or(false),
        )
        .await
    }

    async fn refresh_actors(&self, space_path: String) -> Result<Vec<ActorCandidate>, AppError> {
        let git_state = self.app.state::<GitState>();
        let actor_catalog = self.app.state::<crate::actors::ActorCatalogState>();
        let cli = require_cli(&git_state)?;
        read::refresh_actors(&actor_catalog, &cli, Path::new(&space_path), false).await
    }
}
