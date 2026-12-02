//! Private tree expansion keeps its existing embedded-device owner.
//! It is deliberately absent from the standalone channel.
use crate::{Address, error::AppError, registry::operations};
operations! {
    capability NavigationExpansion;
    trait NavigationExpansionOperations {
        ExpandedPaths => navigation_expanded_paths(space: String)
            -> Vec<String>, AppError; Space, Read; |p| Address::SpaceConfig { space: &p.space, project: None };
        SaveExpandedPaths => navigation_save_expanded_paths(space: String, paths: Vec<String>)
            -> (), AppError; Space, Change; |p| Address::SpaceConfig { space: &p.space, project: None };
    }
}
