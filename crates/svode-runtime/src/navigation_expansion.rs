//! Tree expansion is project-local metadata; only the local Interface
//! binds its channel operations. The paired remote client stays private.
use crate::{Address, error::AppError, registry::operations};
operations! {
    capability NavigationExpansion;
    trait NavigationExpansionOperations {
        ExpandedPaths => navigation_expanded_paths(space: String, project_path: Option<String>)
            -> Vec<String>, AppError; Space, Read; |p| Address::SpaceConfig { space: &p.space, project: p.project_path.as_deref() };
            @channel ["space" => space_path, "projectPath" => project_path];
        SaveExpandedPaths => navigation_save_expanded_paths(space: String, paths: Vec<String>, project_path: Option<String>)
            -> (), AppError; Space, Change; |p| Address::SpaceConfig { space: &p.space, project: p.project_path.as_deref() };
            @channel ["space" => space_path, "projectPath" => project_path];
    }
}
