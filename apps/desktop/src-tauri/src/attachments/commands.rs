//! Device-only file inspection (also used by the existing chat picker).
use crate::AppError;
use svode_core::attachments::import::ManagedImportSourceInfo;

#[tauri::command]
pub(crate) async fn attachments_inspect_import_source(
    source_path: String,
) -> Result<ManagedImportSourceInfo, AppError> {
    Ok(svode_core::attachments::import::inspect_import_source(
        &source_path,
    )?)
}
