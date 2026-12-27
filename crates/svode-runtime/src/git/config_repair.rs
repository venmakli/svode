//! A deliberately selected unreadable root can repair only its actual
//! configuration conflict, using the same Git operations as Changes. It is
//! not a project admission, repository browser or general Git authority.
use super::{
    GitInspectionStatsOperations, GitOperations, GitWorkingTreeOperations, InspectionScope,
    InspectionScopeKind, operations_host::GitOperationHost,
};
use crate::error::AppError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use svode_core::git::conflict_file::FileResolution;
use svode_protocol::RuntimeError;

pub const CONFIG_PATH: &str = ".svode/config.json";

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ConfigRepairAction {
    Status,
    ConflictKinds,
    ConflictFile,
    NativePath,
    WorkingItem { generation: String },
    InspectionStats { generation: String },
    Resolve { resolution: FileResolution },
}

impl ConfigRepairAction {
    pub fn writes(&self) -> bool {
        matches!(self, Self::Resolve { .. })
    }
    /// Status is also the post-resolution read. No source read or write is
    /// permitted once this exact config no longer has conflict markers.
    pub fn needs_conflict(&self) -> bool {
        !matches!(self, Self::Status | Self::ConflictKinds)
    }
}

fn encode<T: Serialize>(item: T) -> Result<Value, RuntimeError> {
    serde_json::to_value(item).map_err(|error| RuntimeError::ResponseEncoding {
        message: error.to_string(),
    })
}

fn scope() -> InspectionScope {
    InspectionScope {
        kind: InspectionScopeKind::File,
        path: CONFIG_PATH.into(),
    }
}

fn repair_status(mut status: svode_core::git::ops::GitStatus) -> svode_core::git::ops::GitStatus {
    status
        .files
        .retain(|file| file.path == CONFIG_PATH && file.state == "conflict");
    status.total_files = status.files.len();
    status.omitted_files = 0;
    status.has_conflicts = !status.files.is_empty();
    status.has_staged = false;
    status.has_unstaged = status.has_conflicts;
    status
}

pub async fn execute(
    host: &(impl GitOperationHost + GitWorkingTreeOperations + GitInspectionStatsOperations),
    root: &Path,
    action: ConfigRepairAction,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))] protected: Option<
        crate::project_runtime::ProtectedConfigRepair<'_>,
    >,
) -> Result<Value, RuntimeError> {
    let path = svode_core::system_path::user_facing_path(root);
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(repair) = &protected {
        svode_core::git::flow::inspect_config_repair(host.git_service().runtime(), root)
            .await
            .map_err(|_| RuntimeError::AddressDenied)?;
        if !repair.current() {
            return Err(RuntimeError::AddressDenied);
        }
    }
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let is_protected = protected.is_some();
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let is_protected = false;
    let value = match action {
        ConfigRepairAction::Status => {
            encode(repair_status(host.git_status(path, Some(false)).await?))
        }
        ConfigRepairAction::ConflictKinds => {
            let mut kinds = host.git_conflict_kinds(path).await?;
            kinds.retain(|item| item.path == CONFIG_PATH && item.also.is_empty());
            encode(kinds)
        }
        ConfigRepairAction::NativePath => {
            encode(crate::content_source::native::NativePathProof::inspect(
                &root.join(CONFIG_PATH),
                false,
            )?)
        }
        ConfigRepairAction::ConflictFile => {
            if is_protected {
                encode(
                    svode_core::git::flow::read_config_repair(host.git_service().runtime(), root)
                        .await
                        .map_err(AppError::from)?,
                )
            } else {
                encode(host.git_conflict_file(path, CONFIG_PATH.into()).await?)
            }
        }
        ConfigRepairAction::WorkingItem { generation } => encode(
            host.git_working_tree_item(path, CONFIG_PATH.into(), generation, Some(scope()))
                .await?,
        ),
        ConfigRepairAction::InspectionStats { generation } => encode(
            host.git_inspection_stats(path, vec![CONFIG_PATH.into()], generation, scope())
                .await?,
        ),
        ConfigRepairAction::Resolve { resolution } => {
            // The config cannot be renamed, duplicated or removed through
            // a repair-only admission. These are normal repository actions.
            if !matches!(
                resolution,
                FileResolution::Places { .. } | FileResolution::Side { .. }
            ) {
                return Err(RuntimeError::AddressDenied);
            }
            let kinds = host.git_conflict_kinds(path.clone()).await?;
            if !kinds
                .iter()
                .any(|kind| kind.path == CONFIG_PATH && kind.also.is_empty())
            {
                return Err(RuntimeError::AddressDenied);
            }
            let expected_version = match &resolution {
                FileResolution::Places { version, .. } => version.clone(),
                FileResolution::Side { .. } if is_protected => {
                    svode_core::git::flow::read_config_repair(host.git_service().runtime(), root)
                        .await
                        .map_err(AppError::from)?
                        .version
                }
                FileResolution::Side { .. } => {
                    host.git_conflict_file(path.clone(), CONFIG_PATH.into())
                        .await?
                        .version
                }
                _ => return Err(RuntimeError::AddressDenied),
            };
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if let Some(repair) = protected {
                let (report, resolved_contents) = svode_core::git::flow::repair_config(
                    host.git_service().runtime(),
                    root,
                    resolution,
                    &expected_version,
                    &|file| repair.file_current(file),
                )
                .await
                .map_err(|error| RuntimeError::operation("git", error))?;
                let mut value = encode(report)?;
                if let Some(resolved_contents) = resolved_contents {
                    let status = repair_status(host.git_status(path, Some(false)).await?);
                    if status.has_conflicts {
                        return Err(RuntimeError::AddressDenied);
                    }
                    repair.finish(&resolved_contents).await?;
                    value["repairStatus"] = encode(status)?;
                }
                return project_report(value);
            }
            let resolution = FileResolution::ConfigRepair {
                expected_version,
                resolution: Box::new(resolution),
            };
            let report = host
                .git_resolve_conflict_file(path, CONFIG_PATH.into(), resolution)
                .await;
            return project_report(encode(
                report.map_err(|error| RuntimeError::operation("git", error))?,
            )?);
        }
    }?;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if protected.is_some_and(|repair| !repair.current()) {
        return Err(RuntimeError::AddressDenied);
    }
    Ok(value)
}

fn project_report(mut value: Value) -> Result<Value, RuntimeError> {
    // Keep the existing typed result/CAS finding, but this one-file
    // repair does not publish the rest of a stopped merge's paths.
    let fields = value.as_object_mut().ok_or(RuntimeError::AddressDenied)?;
    for name in ["files", "kinds", "merged", "service", "renumbered"] {
        if let Some(items) = fields.get_mut(name).and_then(Value::as_array_mut) {
            items.retain(|item| item.as_str() == Some(CONFIG_PATH) || item["path"] == CONFIG_PATH);
        }
    }
    fields.remove("parent");
    fields.remove("remoteStatus");
    Ok(value)
}

pub fn exact_file(root: &Path) -> Result<(), AppError> {
    let file = root.join(CONFIG_PATH);
    if !file.symlink_metadata()?.is_file() || file.canonicalize()? != root.join(CONFIG_PATH) {
        return Err(AppError::PathNotAccessible(
            "Configuration is not the exact registered file".into(),
        ));
    }
    Ok(())
}
