use crate::AppError;
use crate::index::update::IndexUpdateState;
use crate::index::{IndexKey, IndexState};
use std::path::Path;
use svode_core::git::{cli::GitCli, ops, versions::MessageLanguage};
use tauri::{AppHandle, Manager};

pub(crate) async fn invalidate_actor_space(app: &AppHandle, space: &Path) {
    if let Err(error) = crate::actors::invalidate_space(app, space).await {
        tracing::warn!(
            space = %space.display(),
            "failed to invalidate actor catalog after successful Git operation: {error}"
        );
    }
}

fn publish_repository_access(app: &AppHandle, snapshot: &super::access::RepositoryAccessSnapshot) {
    super::access::emit_repository_access_changed(app, &snapshot.repository_id);
}

pub(crate) fn auto_commit_structural_enabled(space_path: &Path) -> bool {
    svode_core::git::policy::effective_user_policy(space_path).auto_commit_structural
}

pub(crate) async fn init_repo_with_policy(cli: &GitCli, path: &Path) -> Result<(), AppError> {
    Ok(
        ops::init_with_optional_scaffold_commit(cli, path, auto_commit_structural_enabled(path))
            .await?,
    )
}

/// The interface language of the author now: version messages are written
/// in it (Stage 11 1.G); English when the preference cannot be read.
pub(crate) fn message_language(app: &AppHandle) -> MessageLanguage {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| svode_runtime::git::message_language(&dir))
        .unwrap_or_default()
}

pub(crate) async fn refresh_synced_repository(app: &AppHandle, cli: &GitCli, path: &Path) {
    let access_state = app.state::<super::access::RepositoryAccessState>();
    let index_state = app.state::<IndexState>();
    let index_updates = app.state::<IndexUpdateState>();
    let evidence = async {
        let store_path = super::access::access_store_path(app)?;
        access_state
            .record_writable_evidence(cli, path, &store_path)
            .await
    }
    .await;
    match evidence {
        Ok(snapshot) => publish_repository_access(app, &snapshot),
        Err(error) => {
            tracing::warn!("failed to record repository write evidence after sync: {error}");
        }
    }
    let key = index_state
        .key_for_space_dir(&path)
        .await
        .unwrap_or_else(|| IndexKey::Root(path.to_path_buf()));
    let changed = ops::diff_after_pull(cli, &path).await.ok();
    if let Some(changed) = &changed {
        if !changed.is_empty() {
            if let Err(e) = crate::index::update::reindex_after_pull(
                &index_state,
                &index_updates,
                &key,
                changed.clone(),
            )
            .await
            {
                tracing::warn!("reindex_after_pull failed: {e}");
            }
        }
    }
    // Root pulls may introduce new inline spaces in `SpaceConfig.spaces`
    // — open pools for newcomers (5.4). For non-root keys, this is a
    // no-op since child spaces don't carry their own `spaces` list under
    // the flat-space invariant.
    if let IndexKey::Root(ref project) = key {
        if let Err(e) = app
            .state::<crate::project_runtime::ProjectRuntimeState>()
            .refresh_after_root_pull(app, project)
            .await
        {
            tracing::warn!("refresh_after_root_pull failed: {e}");
        }
    }
    index_state
        .invalidate_project_backlinks(key.project())
        .await;
    invalidate_actor_space(&app, &path).await;
    let projects = app.state::<crate::project_runtime::ProjectRuntimeState>();
    for signal in svode_runtime::git::post_sync::signals(
        projects.runtime(),
        &key,
        path,
        changed.as_deref().unwrap_or(&[]),
    )
    .await
    {
        app.state::<crate::runtime::RuntimeSignals>()
            .publish(&signal);
    }
    // Every successful sync downloads the LFS files still missing,
    // whatever it brought in (DF-368 R1), unless it could not reach the
    // file server of the repository (DF-378 R4).
    if !cli.file_server_unreachable(path) {
        crate::storage::lfs::download_in_background(app, key);
    }
}
