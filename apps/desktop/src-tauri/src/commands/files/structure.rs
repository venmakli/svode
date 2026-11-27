//! Local runtime host for page-shape conversions.

use super::*;
use crate::runtime::LocalRuntime;
use svode_runtime::pages::StructureOperations;

impl StructureOperations for LocalRuntime<'_> {
    async fn convert_page_to_folder(
        &self,
        space: String,
        file_path: String,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let _new_path = nested_page_path(&file_path)?;
        let authorized_paths = require_page_backlink_mutation_plan(
            app,
            &index_state,
            &space,
            project_path.as_deref(),
            &file_path,
            false,
        )
        .await?;
        let _changing = crate::navigation::path_change(&space);
        let result = scope_authorized_mutation_paths(authorized_paths, async {
            crate::structure::convert_to_folder(
                &space,
                &file_path,
                project_path.as_deref(),
                &index_state,
                &index_updates,
                Some(&autocommit),
            )
            .await
        })
        .await?;
        crate::navigation::artifact_moved(app, &space, &result.old_path, &result.page.path);
        Ok(result.page)
    }

    async fn convert_to_collection(
        &self,
        space: String,
        path: String,
        project_path: Option<String>,
    ) -> Result<ConvertToCollectionCommandResult, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let authorized_paths = require_convert_to_collection_mutation_plan(
            app,
            &index_state,
            &space,
            project_path.as_deref(),
            &path,
        )
        .await?;
        let _changing = crate::navigation::path_change(&space);
        let result = scope_authorized_mutation_paths(authorized_paths, async {
            crate::structure::convert_to_collection(
                &space,
                &path,
                project_path.as_deref(),
                &index_state,
                &index_updates,
                Some(&autocommit),
            )
            .await
        })
        .await?;
        crate::navigation::artifact_moved(app, &space, &result.old_path, &result.collection_path);
        Ok(result)
    }

    async fn convert_page_to_leaf(
        &self,
        space: String,
        file_path: String,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let _new_path = leaf_page_path(&file_path)?;
        let authorized_paths = require_page_backlink_mutation_plan(
            app,
            &index_state,
            &space,
            project_path.as_deref(),
            &file_path,
            false,
        )
        .await?;
        let _changing = crate::navigation::path_change(&space);
        let result = scope_authorized_mutation_paths(authorized_paths, async {
            crate::structure::convert_to_leaf(
                &space,
                &file_path,
                project_path.as_deref(),
                &index_state,
                &index_updates,
                Some(&autocommit),
            )
            .await
        })
        .await?;
        crate::navigation::artifact_moved(app, &space, &result.old_path, &result.page.path);
        Ok(result.page)
    }

    async fn convert_bare_folder_to_collection(
        &self,
        space: String,
        folder_path: String,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let authorized_paths = require_convert_to_collection_mutation_plan(
            app,
            &index_state,
            &space,
            project_path.as_deref(),
            &folder_path,
        )
        .await?;
        Ok(scope_authorized_mutation_paths(authorized_paths, async {
            crate::structure::convert_to_collection(
                &space,
                &folder_path,
                project_path.as_deref(),
                &index_state,
                &index_updates,
                Some(&autocommit),
            )
            .await
        })
        .await?
        .page)
    }

    async fn duplicate_page(
        &self,
        space: String,
        file_path: String,
        project_path: Option<String>,
    ) -> Result<Page, AppError> {
        let app = self.app;
        let index_state = self.app.state::<IndexState>();
        let index_updates = self.app.state::<IndexUpdateState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        require_repository_mutation(app, Path::new(&space)).await?;
        crate::structure::duplicate(
            &space,
            &file_path,
            project_path.as_deref(),
            &index_state,
            &index_updates,
            Some(&autocommit),
        )
        .await
    }
}
