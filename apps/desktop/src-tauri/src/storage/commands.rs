use std::path::Path;

use serde::Serialize;
use tauri::{AppHandle, State};

use crate::error::AppError;
use crate::index::IndexState;
use svode_core::attachments::format::mime_for;

/// File data for the existing device-side chat attachment preview.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalFileData {
    pub name: String,
    /// Raw bytes for the existing device-side image preview.
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

/// Device-side image preview used by the existing chat attachment badges.
/// Managed project uploads do not use this JSON byte path.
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
    let mime_type = mime_for(&ext);

    Ok(LocalFileData {
        name,
        bytes,
        mime_type: mime_type.to_string(),
    })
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
