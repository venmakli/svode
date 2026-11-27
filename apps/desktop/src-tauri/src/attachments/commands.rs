use std::path::Path;
use std::sync::Arc;

use tauri::{AppHandle, State};

use crate::AppError;
use crate::git::GitState;
use crate::git::access::{require_repository_mutation_paths, scope_authorized_mutation_paths};
use crate::index::IndexState;
use svode_core::git::autocommit::AutocommitService;
use svode_runtime::attachments::{AttachmentOperations, AttachmentsSnapshot};

use crate::runtime::LocalRuntime;

use super::import::{
    ManagedImportResult, ManagedImportSourceInfo, MutationOrigin, execute_managed_import,
    inspect_import_source, plan_managed_import,
};
use super::source::{list_attachment_branch, list_registered_owner, resolve_attachment_owner};

impl AttachmentOperations for LocalRuntime<'_> {
    async fn attachments_list(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: Option<String>,
        branch_path: Option<String>,
    ) -> Result<AttachmentsSnapshot, AppError> {
        let owner = resolve_attachment_owner(
            Path::new(&project_path),
            space_id.as_deref(),
            owner_path.as_deref(),
        )?;
        match branch_path {
            Some(path) => list_attachment_branch(owner, &path).await,
            None => list_registered_owner(owner).await,
        }
    }
}

#[tauri::command]
pub(crate) async fn attachments_inspect_import_source(
    source_path: String,
) -> Result<ManagedImportSourceInfo, AppError> {
    inspect_import_source(&source_path)
}

#[tauri::command]
pub(crate) async fn attachments_import_file(
    app: AppHandle,
    project_path: String,
    space_id: Option<String>,
    content_path: String,
    source_path: String,
    file_name: Option<String>,
    index_state: State<'_, IndexState>,
    index_updates: State<'_, crate::index::update::IndexUpdateState>,
    autocommit: State<'_, Arc<AutocommitService>>,
    git_state: State<'_, GitState>,
) -> Result<ManagedImportResult, AppError> {
    let plan = plan_managed_import(
        &index_state,
        Path::new(&project_path),
        space_id.as_deref(),
        &content_path,
        Path::new(&source_path),
        file_name.as_deref(),
    )
    .await?;
    let authorized_paths = plan.affected_paths().to_vec();
    require_repository_mutation_paths(&app, authorized_paths.clone()).await?;
    scope_authorized_mutation_paths::<_, _, AppError>(authorized_paths, async {
        let result = execute_managed_import(
            &git_state,
            &index_state,
            &index_updates,
            Some(&autocommit),
            MutationOrigin::Desktop,
            plan,
        )
        .await?;
        super::delivery::emit_managed_import_invalidations(&app, &result.delivery);
        Ok(result)
    })
    .await
}
