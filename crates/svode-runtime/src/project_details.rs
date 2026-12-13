use std::path::Path;

use svode_core::index::resolver::SpaceStatus;
use svode_core::space_config::SpaceConfig;
use svode_core::storage::lfs::LfsState;
use svode_core::system_path;

use crate::{Address, AddressResolver, error::AppError, projects::SpaceInfo, registry::operations};

operations! {
    capability ProjectDetails;
    trait ProjectDetailsOperations {
        ListSpaces => list_spaces(space_path: String)
          -> Vec<SpaceInfo>, AppError; Project, Read; |p| Address::Project(&p.space_path);
          @channel ["spacePath" => project_path];
        GetSpaceConfig => get_space_config(space_path: String)
          -> SpaceConfig, AppError; Space, Read; |p| Address::SpaceConfig { space: &p.space_path, project: None };
          @channel ["spacePath" => space_path];
    }
}

impl<T: AddressResolver + Sync> ProjectDetailsOperations for T {
    async fn list_spaces(&self, space_path: String) -> Result<Vec<SpaceInfo>, AppError> {
        blocking(move || list_spaces(Path::new(&space_path))).await
    }

    async fn get_space_config(&self, space_path: String) -> Result<SpaceConfig, AppError> {
        blocking(move || Ok(svode_core::space_config::read(Path::new(&space_path))?)).await
    }
}

async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| AppError::General(format!("Background task failed: {error}")))?
}

/// List spaces of a space by reading its config and resolving paths.
pub fn list_spaces(parent_path: &Path) -> Result<Vec<SpaceInfo>, AppError> {
    Ok(
        svode_core::content_tree::list_project_children(parent_path)?
            .into_iter()
            .map(|child| SpaceInfo {
                id: child.id,
                name: child.name,
                icon: child.icon,
                description: child.description,
                path: system_path::user_facing_path(&child.path),
                relative_path: Some(child.folder),
                machine_name: None,
                machine_address: None,
                has_spaces: child.has_spaces,
                has_schema: child.has_schema,
                has_app: child.has_app,
                last_opened: None,
                status: match child.status {
                    svode_core::page::SpaceReadiness::Ready => SpaceStatus::Ready,
                    svode_core::page::SpaceReadiness::Missing => SpaceStatus::Missing,
                    svode_core::page::SpaceReadiness::Broken => SpaceStatus::Broken,
                },
                lfs_state: LfsState::NotApplicable,
                project_restriction: None,
                config_unreadable: child.config_unreadable,
            })
            .collect(),
    )
}
