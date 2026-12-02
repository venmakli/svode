//! Read-only App manifest inspection; launching and byte delivery are separate.
use crate::apps::AppManifestInspection;
use crate::error::AppError;
use crate::{Address, registry::operations};
use std::path::Path;
use svode_core::apps::manifest::{read_and_validate_manifest, resolve_app_owner};

operations! {
    capability AppManifest;
    trait AppManifestOperations {
        Inspect => app_manifest_metadata(project_path: String, space_id: Option<String>, owner_path: String)
          -> AppManifestInspection, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
    }
}

impl<T: crate::AddressResolver + Sync> AppManifestOperations for T {
    async fn app_manifest_metadata(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: String,
    ) -> Result<AppManifestInspection, AppError> {
        let owner = resolve_app_owner(Path::new(&project_path), space_id.as_deref(), &owner_path)?;
        // The caller's repository-relative owner is enough for this projection.
        // Never return an absolute host path or byte-delivery capability.
        let owner_directory = owner_path;
        Ok(match read_and_validate_manifest(&owner.owner_path)? {
            None => AppManifestInspection::Missing { owner_directory },
            Some(Err(diagnostics)) => AppManifestInspection::Invalid {
                owner_directory,
                diagnostics,
            },
            Some(Ok(runtime)) => AppManifestInspection::Metadata {
                owner_directory,
                runtime_type: runtime.runtime_type(),
            },
        })
    }
}
