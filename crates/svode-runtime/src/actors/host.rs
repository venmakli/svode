//! Common contributor and Agent Actor operations for both placements.
use crate::actors::{
    ActorCandidateOperations, ActorMailmapSaveResult, ActorMailmapSaveReview,
    ActorMailmapSaveReviewResult, ActorMutationAction, ActorMutationApplyResult,
    ActorMutationPreviewResult, ActorMutationReview, ActorOperations,
};
use crate::error::AppError;
use std::path::{Path, PathBuf};
use svode_core::actors::resolver::{
    ActorActivity, ActorCandidate, ActorCatalog, ActorCatalogState,
};
use svode_core::git::access::RepositoryAccessState;
use svode_core::git::autocommit::AutocommitService;
use svode_core::git::state::GitRuntime;

pub trait ActorHost: Sync {
    /// Editing a contributor can also update a local Git identity. Remote
    /// participants edit portable mailmap data, never the host's settings.
    fn actor_local_git_config_allowed(&self) -> bool {
        true
    }
    fn actor_git(&self) -> &GitRuntime;
    fn actor_catalog(&self) -> &ActorCatalogState;
    fn actor_access(&self) -> &RepositoryAccessState;
    fn actor_autocommit(&self) -> &AutocommitService;
    fn access_store_path(&self) -> Result<PathBuf, AppError>;
    fn emit_actor_published(&self, repository: &Path, generation: u64);
    fn emit_agent_actor_invalidation(&self, project: &Path, owner: &Path);
    fn person_renamed(&self, project: &Path, space: &Path, from: &str, to: &str);
}

impl<T: ActorHost + Sync> ActorOperations for T {
    async fn actors_get_catalog(&self, space_path: String) -> Result<ActorCatalog, AppError> {
        let git_state = self.actor_git();
        let actor_catalog = self.actor_catalog();
        let cli = git_state.require_cli()?;
        Ok(actor_catalog
            .snapshot(&cli, Path::new(&space_path))
            .await?
            .catalog())
    }

    async fn actors_refresh_catalog(&self, space_path: String) -> Result<ActorCatalog, AppError> {
        let git_state = self.actor_git();
        let actor_catalog = self.actor_catalog();
        let cli = git_state.require_cli()?;
        Ok(actor_catalog
            .refresh(&cli, Path::new(&space_path))
            .await?
            .catalog())
    }

    async fn actors_get_activity(
        &self,
        space_path: String,
        canonical_email: String,
        selected_year: Option<i32>,
        selected_day: Option<String>,
        cursor: Option<String>,
    ) -> Result<ActorActivity, AppError> {
        let git_state = self.actor_git();
        let actor_catalog = self.actor_catalog();
        let cli = git_state.require_cli()?;
        actor_catalog
            .activity(
                &cli,
                Path::new(&space_path),
                &canonical_email,
                selected_year,
                selected_day.as_deref(),
                cursor.as_deref(),
            )
            .await
            .map_err(Into::into)
    }

    async fn actors_preview_mutation(
        &self,
        project_path: String,
        space_path: String,
        action: ActorMutationAction,
    ) -> Result<ActorMutationPreviewResult, AppError> {
        let git_state = self.actor_git();
        let access_state = self.actor_access();
        let actor_catalog = self.actor_catalog();
        let cli = git_state.require_cli()?;
        super::mutations::preview(
            &cli,
            Path::new(&project_path),
            Path::new(&space_path),
            action,
            &self.access_store_path()?,
            access_state,
            actor_catalog,
            self.actor_local_git_config_allowed(),
        )
        .await
    }

    async fn actors_apply_mutation(
        &self,
        project_path: String,
        space_path: String,
        review: ActorMutationReview,
    ) -> Result<ActorMutationApplyResult, AppError> {
        let git_state = self.actor_git();
        let autocommit = self.actor_autocommit();
        let access_state = self.actor_access();
        let actor_catalog = self.actor_catalog();
        let cli = git_state.require_cli()?;
        super::mutations::apply(
            &cli,
            Path::new(&project_path),
            Path::new(&space_path),
            review,
            self,
            git_state,
            autocommit,
            access_state,
            actor_catalog,
        )
        .await
    }

    async fn actors_get_mailmap_save_review(
        &self,
        project_path: String,
        space_path: String,
    ) -> Result<ActorMailmapSaveReviewResult, AppError> {
        let git_state = self.actor_git();
        let actor_catalog = self.actor_catalog();
        let cli = git_state.require_cli()?;
        super::mutations::get_mailmap_save_review(
            &cli,
            Path::new(&project_path),
            Path::new(&space_path),
            git_state,
            actor_catalog,
        )
        .await
    }

    async fn actors_save_mailmap(
        &self,
        project_path: String,
        space_path: String,
        review: ActorMailmapSaveReview,
    ) -> Result<ActorMailmapSaveResult, AppError> {
        let git_state = self.actor_git();
        let autocommit = self.actor_autocommit();
        let actor_catalog = self.actor_catalog();
        let cli = git_state.require_cli()?;
        super::mutations::save_mailmap(
            &cli,
            Path::new(&project_path),
            Path::new(&space_path),
            review,
            git_state,
            autocommit,
            actor_catalog,
        )
        .await
    }
}

impl<T: ActorHost + Sync> ActorCandidateOperations for T {
    async fn list_actors(
        &self,
        space_path: String,
        _all_time: Option<bool>,
    ) -> Result<Vec<ActorCandidate>, AppError> {
        let cli = self.actor_git().require_cli()?;
        Ok(self
            .actor_catalog()
            .snapshot(&cli, Path::new(&space_path))
            .await?
            .candidates())
    }

    async fn refresh_actors(&self, space_path: String) -> Result<Vec<ActorCandidate>, AppError> {
        let cli = self.actor_git().require_cli()?;
        Ok(self
            .actor_catalog()
            .refresh(&cli, Path::new(&space_path))
            .await?
            .candidates())
    }
}
