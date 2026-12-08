//! Target selection for local MCP calls, before any host admission or effects.
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use svode_core::page::resolve_space_target;
use svode_core::{space_config, system_path};
use svode_tools::error::ToolError;

use crate::error::AppError;

/// Addressed target candidate only. It is not a physical claim or caller
/// authorization; the accepting host must establish those independently.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveProjectContext {
    pub project_path: String,
    pub active_space_id: Option<String>,
    pub active_space_path: String,
}

/// Optional caller path observations, separate from identity and provenance.
#[derive(Debug, Clone, Copy, Default)]
pub struct CallerPaths<'a> {
    pub project_path: Option<&'a Path>,
    pub caller_cwd: Option<&'a Path>,
}

impl<'a> CallerPaths<'a> {
    /// Legacy textual addressing treats whitespace-only values as absent.
    pub fn from_text(project_path: Option<&'a str>, caller_cwd: Option<&'a str>) -> Self {
        fn nonempty_path(value: Option<&str>) -> Option<&Path> {
            value
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(Path::new)
        }
        Self {
            project_path: nonempty_path(project_path),
            caller_cwd: nonempty_path(caller_cwd),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ContextError {
    #[error("caller cwd '{path}' is not accessible: {source}")]
    CallerCwdNotAccessible {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("project path '{path}' is not accessible: {source}")]
    ProjectPathNotAccessible {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(transparent)]
    Source(#[from] AppError),
}

impl From<ContextError> for ToolError {
    fn from(error: ContextError) -> Self {
        match error {
            error @ ContextError::CallerCwdNotAccessible { .. } => {
                Self::new("CALLER_CWD_NOT_ACCESSIBLE", error.to_string())
            }
            error @ ContextError::ProjectPathNotAccessible { .. } => {
                Self::new("PROJECT_PATH_NOT_ACCESSIBLE", error.to_string())
            }
            ContextError::Source(source) => source.into(),
        }
    }
}

/// Resolve once for the entire request. Only if neither explicit path nor
/// caller cwd addresses a Project does the host's current active context
/// become the frozen selection. Invalid caller paths never fall back.
pub fn resolve_context(
    config_dir: Option<&Path>,
    paths: CallerPaths<'_>,
    active_context: impl FnOnce() -> Option<ActiveProjectContext>,
) -> Result<Option<ActiveProjectContext>, ContextError> {
    Ok(resolve_caller_context(config_dir, paths)?.or_else(active_context))
}

/// Whether the caller's paths now address a Project (e.g. after creation).
/// The active window is deliberately not consulted for this follow-up check.
pub fn caller_addresses_project(
    config_dir: Option<&Path>,
    paths: CallerPaths<'_>,
    project: &Path,
) -> bool {
    let (Ok(Some(context)), Ok(project)) = (
        resolve_caller_context(config_dir, paths),
        project.canonicalize(),
    ) else {
        return false;
    };
    Path::new(&context.project_path) == Path::new(&system_path::user_facing_path(&project))
}

fn resolve_caller_context(
    config_dir: Option<&Path>,
    paths: CallerPaths<'_>,
) -> Result<Option<ActiveProjectContext>, ContextError> {
    let caller_cwd = canonical_caller_cwd(paths.caller_cwd)?;
    if let Some(project_path) = paths.project_path {
        return Ok(Some(context_for_project_cwd(
            project_path,
            caller_cwd.as_deref(),
        )?));
    }
    let Some(cwd) = caller_cwd else {
        return Ok(None);
    };
    let Some(root) = resolve_project_root_for_cwd(config_dir, &cwd)? else {
        return Ok(None);
    };
    Ok(Some(context_for_project_cwd(&root, Some(&cwd))?))
}

fn canonical_caller_cwd(caller_cwd: Option<&Path>) -> Result<Option<PathBuf>, ContextError> {
    caller_cwd
        .map(|path| {
            path.canonicalize()
                .map_err(|source| ContextError::CallerCwdNotAccessible {
                    path: path.to_path_buf(),
                    source,
                })
        })
        .transpose()
}

fn context_for_project_cwd(
    project_path: &Path,
    caller_cwd: Option<&Path>,
) -> Result<ActiveProjectContext, ContextError> {
    let project =
        project_path
            .canonicalize()
            .map_err(|source| ContextError::ProjectPathNotAccessible {
                path: project_path.to_path_buf(),
                source,
            })?;
    let child = caller_cwd
        .filter(|cwd| cwd.starts_with(&project))
        .and_then(|cwd| svode_core::page::ready_child_space_for_directory(&project, cwd));
    let active_space_id = child.as_ref().map(|(space_id, _)| space_id.clone());
    let active_space_path = child
        .map(|(_, path)| path.to_string_lossy().to_string())
        .or_else(|| Some(project.to_string_lossy().to_string()));
    Ok(build_context(
        project.to_string_lossy().to_string(),
        active_space_id,
        active_space_path,
    )?)
}

fn resolve_project_root_for_cwd(
    config_dir: Option<&Path>,
    cwd: &Path,
) -> Result<Option<PathBuf>, AppError> {
    if let Some(config_dir) = config_dir
        && let Some(root) = registry_project_root_for_cwd(config_dir, cwd)?
    {
        return Ok(Some(root));
    }

    Ok(ancestor_svode_project_root(cwd))
}

fn registry_project_root_for_cwd(
    config_dir: &Path,
    cwd: &Path,
) -> Result<Option<PathBuf>, AppError> {
    let registry = svode_core::project::registry::read(config_dir).map_err(AppError::from)?;
    let mut best: Option<PathBuf> = None;

    for entry in registry.spaces {
        let Ok(root) = PathBuf::from(entry.path).canonicalize() else {
            continue;
        };
        if !cwd.starts_with(&root) || space_config::read(&root).is_err() {
            continue;
        }
        let replace = best
            .as_ref()
            .is_none_or(|current| root.components().count() > current.components().count());
        if replace {
            best = Some(root);
        }
    }

    Ok(best)
}

fn ancestor_svode_project_root(cwd: &Path) -> Option<PathBuf> {
    let mut root = None;
    for candidate in cwd.ancestors() {
        if space_config::read(candidate).is_ok() {
            root = Some(candidate.to_path_buf());
        }
    }
    root
}

pub fn build_context(
    project_path: String,
    active_space_id: Option<String>,
    active_space_path: Option<String>,
) -> Result<ActiveProjectContext, AppError> {
    let target = resolve_space_target(Path::new(&project_path), active_space_id.as_deref())?;
    if let Some(provided_path) = active_space_path.filter(|path| !path.trim().is_empty()) {
        let provided_path =
            canonicalize_context_path("active space", PathBuf::from(provided_path))?;
        if provided_path != target.space_path {
            return Err(AppError::PathNotAccessible(format!(
                "active space '{}' does not match registered target '{}'",
                provided_path.display(),
                target.space_path.display()
            )));
        }
    }
    if !target.space_path.starts_with(&target.project_path) {
        return Err(AppError::PathNotAccessible(format!(
            "active space '{}' is outside project '{}'",
            target.space_path.display(),
            target.project_path.display()
        )));
    }
    Ok(ActiveProjectContext {
        project_path: system_path::user_facing_path(&target.project_path),
        active_space_id: target.space_id,
        active_space_path: system_path::user_facing_path(&target.space_path),
    })
}

fn canonicalize_context_path(label: &str, path: PathBuf) -> Result<PathBuf, AppError> {
    path.canonicalize().map_err(|error| {
        AppError::PathNotAccessible(format!(
            "{label} path '{}' could not be canonicalized: {error}",
            path.display()
        ))
    })
}

#[cfg(test)]
mod tests;
