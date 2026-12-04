use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tauri::{AppHandle, State};

use super::assets;
use crate::error::AppError;
use crate::git::GitState;
use crate::git::access::require_repository_mutation;
use crate::index::IndexState;
use crate::repo_path::{RootMode, repo_relative_from_base};
use crate::space::types::AssetsStrategy;
use svode_core::git::autocommit::{AutocommitService, StructuralChange, StructuralOp};
use svode_runtime::storage::scope::resolve_effective_storage_scope_for_key;

/// File data returned to the frontend after reading a user-selected path.
/// Used to construct a `File` object on the JS side so Plate's media
/// placeholder flow can consume it like a browser-picked file.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalFileData {
    pub name: String,
    /// Raw file bytes. Serialized as a JSON number array — for realistic
    /// asset sizes (images ~MB) this is fine; very large videos hit the
    /// same 3.5x overhead as `upload_asset`.
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

/// Read a local file selected via the native Tauri dialog plugin and hand
/// it to the frontend so Plate can wrap it in a `File` and flow through the
/// normal upload placeholder pipeline. This is the macOS workaround for
/// WKWebView silently ignoring the `<input accept>` attribute — see
/// `src/lib/native-file-picker.ts`.
#[tauri::command]
pub async fn read_file_for_upload(path: String) -> Result<LocalFileData, AppError> {
    let p = Path::new(&path);

    let name = p
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| AppError::PathNotAccessible(path.clone()))?
        .to_string();

    let bytes = tokio::fs::read(&p).await?;

    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let mime_type = assets::mime_for(&ext);

    Ok(LocalFileData {
        name,
        bytes,
        mime_type: mime_type.to_string(),
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadResponse {
    pub space_id: Option<String>,
    pub rel_path: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub mime: String,
}

#[tauri::command]
pub async fn upload_asset(
    app: AppHandle,
    project_path: String,
    document_abs_path: String,
    file_name: String,
    bytes: Vec<u8>,
    document_id: Option<String>,
    git_state: State<'_, GitState>,
    autocommit: State<'_, Arc<AutocommitService>>,
    index_state: State<'_, IndexState>,
) -> Result<UploadResponse, AppError> {
    use svode_core::git::version_context::{AuthorSource, VERSION_AUTHORITY_ACTIVE};
    let project = PathBuf::from(&project_path);
    let doc_abs = PathBuf::from(&document_abs_path);

    // Resolve the owning pool (root or child space) for the document path.
    // We only use the IndexKey from this — the asset path is computed below.
    let (key, _rel_doc) = index_state.resolve(&project, &doc_abs).await?;
    let scope = resolve_effective_storage_scope_for_key(&index_state.core, &project, key).await?;
    svode_core::storage::policy::supported_strategy(&scope.config.strategy)?;
    let work = (VERSION_AUTHORITY_ACTIVE
        && !matches!(scope.config.strategy, AssetsStrategy::Local))
    .then(|| git_state.runtime().version_work(AuthorSource::GitConfig));
    let upload = async {
        require_repository_mutation(&app, &scope.repo_dir).await?;
        let pool = index_state.get_or_create(&scope.pool_key).await?;
        let scoped_document_id =
            document_id_for_scope(&doc_abs, &scope.pool_dir, document_id.as_deref());

        let result = assets::upload(
            &pool,
            &scope.pool_dir,
            &bytes,
            &file_name,
            scoped_document_id.as_deref(),
        )
        .await?;

        // Stage via autocommit unless the active strategy keeps assets out of git
        // entirely (Local strategy). All other strategies need the file tracked
        // so it shows up in `Changes` and ends up in the next commit.
        if !matches!(scope.config.strategy, AssetsStrategy::Local) {
            autocommit.schedule_structural_paths(
                project.clone(),
                scope.repo_dir.clone(),
                StructuralChange::new(StructuralOp::Create(result.rel_path.clone())),
                vec![scope.pool_dir.join(&result.rel_path)],
            );
        }

        let space_id = IndexState::space_id_for_key(&scope.pool_key);
        Ok(UploadResponse {
            space_id,
            rel_path: result.rel_path,
            file_name: result.file_name,
            size_bytes: result.size_bytes,
            mime: result.mime,
        })
    };
    match work {
        Some(work) => work.scope(upload).await,
        None => upload.await,
    }
}

fn document_id_for_scope(
    document_abs_path: &Path,
    pool_dir: &Path,
    fallback: Option<&str>,
) -> Option<String> {
    repo_relative_from_base(pool_dir, document_abs_path, RootMode::Reject)
        .ok()
        .or_else(|| fallback.map(ToString::to_string))
}

/// A deliberate external open is a device effect, not a WebView source.
/// Reuse the shared asset target policy rather than granting file:// access.
#[tauri::command]
pub async fn open_asset_external(
    app: AppHandle,
    project_path: String,
    space_id: Option<String>,
    document_path: String,
    asset_path: String,
    index_state: State<'_, IndexState>,
) -> Result<(), AppError> {
    let (target_space, path) = svode_runtime::content_source::resolve_asset(
        &index_state.core,
        &project_path,
        space_id,
        Some(&document_path),
        &asset_path,
    )
    .await
    .map_err(|_| AppError::PathNotAccessible("Asset source is unavailable".into()))?;
    let owner = svode_runtime::attachments::source::resolve_registered_owner(
        Path::new(&project_path),
        target_space.as_deref(),
    )?;
    let candidate = owner.space_path.join(path);
    let canonical = std::fs::canonicalize(candidate)?;
    if !canonical.starts_with(&owner.space_path) || !canonical.is_file() {
        return Err(AppError::PathNotAccessible(
            "Asset outside its registered Space".into(),
        ));
    }
    crate::external_apps::open_file(&app, &canonical, None)
        .map_err(|_| AppError::General("Could not open asset".into()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::document_id_for_scope;

    #[test]
    fn document_id_for_scope_uses_effective_pool_relative_path() {
        let pool = Path::new("/project");
        let document = Path::new("/project/child/README.md");

        assert_eq!(
            document_id_for_scope(document, pool, Some("README.md")),
            Some("child/README.md".to_string())
        );
    }

    #[test]
    fn document_id_for_scope_falls_back_when_document_is_outside_pool() {
        let pool = Path::new("/project");
        let document = Path::new("/other/README.md");

        assert_eq!(
            document_id_for_scope(document, pool, Some("README.md")),
            Some("README.md".to_string())
        );
    }
}
