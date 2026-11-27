use std::path::Path;
use std::sync::Arc;

use tauri::Manager;

use super::{ActorActivity, ActorCatalog, ActorCatalogState};
use crate::AppError;
use crate::git::GitState;
use crate::git::access::RepositoryAccessState;
use crate::git::require_cli;
use crate::runtime::LocalRuntime;
use svode_core::git::autocommit::AutocommitService;
use svode_runtime::actors::{
    ActorMailmapSaveResult, ActorMailmapSaveReview, ActorMailmapSaveReviewResult,
    ActorMutationAction, ActorMutationApplyResult, ActorMutationPreviewResult, ActorMutationReview,
    ActorOperations,
};

impl ActorOperations for LocalRuntime<'_> {
    async fn actors_get_catalog(&self, space_path: String) -> Result<ActorCatalog, AppError> {
        let git_state = self.app.state::<GitState>();
        let actor_catalog = self.app.state::<ActorCatalogState>();
        let cli = require_cli(&git_state)?;
        Ok(actor_catalog
            .snapshot(&cli, Path::new(&space_path))
            .await?
            .catalog())
    }

    async fn actors_refresh_catalog(&self, space_path: String) -> Result<ActorCatalog, AppError> {
        let git_state = self.app.state::<GitState>();
        let actor_catalog = self.app.state::<ActorCatalogState>();
        let cli = require_cli(&git_state)?;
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
        let git_state = self.app.state::<GitState>();
        let actor_catalog = self.app.state::<ActorCatalogState>();
        let cli = require_cli(&git_state)?;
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
        let app = self.app;
        let git_state = self.app.state::<GitState>();
        let access_state = self.app.state::<RepositoryAccessState>();
        let actor_catalog = self.app.state::<ActorCatalogState>();
        let cli = require_cli(&git_state)?;
        super::mutations::preview(
            &cli,
            Path::new(&project_path),
            Path::new(&space_path),
            action,
            app,
            &access_state,
            &actor_catalog,
        )
        .await
    }

    async fn actors_apply_mutation(
        &self,
        project_path: String,
        space_path: String,
        review: ActorMutationReview,
    ) -> Result<ActorMutationApplyResult, AppError> {
        let app = self.app;
        let git_state = self.app.state::<GitState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let access_state = self.app.state::<RepositoryAccessState>();
        let actor_catalog = self.app.state::<ActorCatalogState>();
        let cli = require_cli(&git_state)?;
        super::mutations::apply(
            &cli,
            Path::new(&project_path),
            Path::new(&space_path),
            review,
            app,
            &git_state,
            &autocommit,
            &access_state,
            &actor_catalog,
        )
        .await
    }

    async fn actors_get_mailmap_save_review(
        &self,
        project_path: String,
        space_path: String,
    ) -> Result<ActorMailmapSaveReviewResult, AppError> {
        let git_state = self.app.state::<GitState>();
        let actor_catalog = self.app.state::<ActorCatalogState>();
        let cli = require_cli(&git_state)?;
        super::mutations::get_mailmap_save_review(
            &cli,
            Path::new(&project_path),
            Path::new(&space_path),
            &git_state,
            &actor_catalog,
        )
        .await
    }

    async fn actors_save_mailmap(
        &self,
        project_path: String,
        space_path: String,
        review: ActorMailmapSaveReview,
    ) -> Result<ActorMailmapSaveResult, AppError> {
        let git_state = self.app.state::<GitState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let actor_catalog = self.app.state::<ActorCatalogState>();
        let cli = require_cli(&git_state)?;
        super::mutations::save_mailmap(
            &cli,
            Path::new(&project_path),
            Path::new(&space_path),
            review,
            &git_state,
            &autocommit,
            &actor_catalog,
        )
        .await
    }
}
