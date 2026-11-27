use std::collections::BTreeMap;
use std::path::Path;
use svode_runtime::projects::SpaceInfo;

use crate::error::AppError;
use crate::files::{TreeNode, tree};

use super::project;

pub fn list_recursive(space: &str) -> Result<Vec<TreeNode>, AppError> {
    tree::build_tree(space)
}

pub fn list_children_checked(
    space: &str,
    parent_path: Option<&str>,
) -> Result<Vec<tree::TreeChildNode>, tree::TreeLoadError> {
    tree::list_tree_children_checked(space, parent_path)
}

pub fn replace_order_sections(
    space: &Path,
    sections: BTreeMap<String, Vec<String>>,
) -> Result<bool, AppError> {
    Ok(svode_core::content_tree::replace_order_sections(
        space, sections,
    )?)
}

pub fn list_child_spaces(project_path: &Path) -> Result<Vec<SpaceInfo>, AppError> {
    project::list_spaces(project_path)
}
