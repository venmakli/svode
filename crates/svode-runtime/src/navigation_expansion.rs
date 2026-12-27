//! Tree expansion is project-local metadata; only the local Interface
//! binds its channel operations. The paired remote client stays private.
use crate::{error::AppError, registry::operations};
operations! {
    routes svode_protocol::routing::operations;
    trait NavigationExpansionOperations {
        ExpandedPaths => navigation_expanded_paths(space: String, project_path: Option<String>)
            -> Vec<String>, AppError;
        SaveExpandedPaths => navigation_save_expanded_paths(space: String, paths: Vec<String>, project_path: Option<String>)
            -> (), AppError;
    }
}
