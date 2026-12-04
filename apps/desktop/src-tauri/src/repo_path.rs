use crate::AppError;

pub use svode_core::git::path::RootMode;

pub fn normalize_repo_relative(path: &str, root_policy: RootMode) -> Result<String, AppError> {
    Ok(svode_core::git::path::normalize_repo_relative(
        path,
        root_policy,
    )?)
}
