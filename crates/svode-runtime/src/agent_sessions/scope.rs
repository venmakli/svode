use std::fs;
use std::path::{Component, Path, PathBuf};

use svode_core::content_tree::{ProjectChild, list_project_children};
use svode_core::page::SpaceReadiness;
use svode_core::system_path;

use crate::agent_sessions::catalog::{
    AgentSession, AgentSessionScope, AgentSessionScopeConfidence, AgentSessionScopeKind,
    AgentSessionScopeStatus,
};
use crate::error::AppError;

#[derive(Debug, Clone)]
pub(super) struct ScopeIndex {
    entries: Vec<ScopeEntry>,
}

#[derive(Debug, Clone)]
struct ScopeEntry {
    kind: AgentSessionScopeKind,
    status: AgentSessionScopeStatus,
    path: PathBuf,
    project_path: String,
    space_id: Option<String>,
    space_path: Option<String>,
}

impl ScopeIndex {
    pub(super) fn new(project: &Path, child_spaces: Vec<ProjectChild>) -> Result<Self, AppError> {
        let project_path = project.to_string_lossy().into_owned();
        let mut entries = vec![ScopeEntry {
            kind: AgentSessionScopeKind::Project,
            status: AgentSessionScopeStatus::Ready,
            path: project.to_path_buf(),
            project_path: project_path.clone(),
            space_id: None,
            space_path: None,
        }];

        for space in child_spaces {
            let Some(path) = normalize_existing_or_lexical(&space.path) else {
                continue;
            };
            entries.push(ScopeEntry {
                kind: AgentSessionScopeKind::Space,
                status: scope_status(space.status),
                project_path: project_path.clone(),
                space_id: Some(space.id),
                space_path: Some(path.to_string_lossy().into_owned()),
                path,
            });
        }

        entries.sort_by(|a, b| {
            b.path
                .components()
                .count()
                .cmp(&a.path.components().count())
        });
        Ok(Self { entries })
    }

    pub(super) fn resolve_origin(&self, space_id: Option<&str>) -> Option<AgentSessionScope> {
        let mut entries = self
            .entries
            .iter()
            .filter(|entry| entry.space_id.as_deref() == space_id);
        let entry = entries.next()?;
        entries
            .next()
            .is_none()
            .then(|| entry.scope(AgentSessionScopeConfidence::Exact, &entry.path))
    }

    pub(super) fn resolve(&self, cwd: &Path) -> Option<AgentSessionScope> {
        let entry = self
            .entries
            .iter()
            .find(|entry| cwd == entry.path || cwd.starts_with(&entry.path))?;
        let confidence = if cwd == entry.path {
            AgentSessionScopeConfidence::Exact
        } else {
            AgentSessionScopeConfidence::CwdPrefix
        };

        Some(entry.scope(confidence, cwd))
    }
}

impl ScopeEntry {
    fn scope(&self, confidence: AgentSessionScopeConfidence, cwd: &Path) -> AgentSessionScope {
        AgentSessionScope {
            kind: self.kind,
            status: self.status,
            confidence,
            project_path: self.project_path.clone(),
            space_id: self.space_id.clone(),
            space_path: self.space_path.clone(),
            cwd: Some(cwd.to_string_lossy().into_owned()),
        }
    }
}

/// The project folder and the folders of its Spaces, as the scope index
/// resolves them; a Space list that cannot be read leaves the project only.
pub(super) fn project_folders(project: &Path) -> Vec<PathBuf> {
    let spaces = load_child_spaces(project).unwrap_or_default();
    std::iter::once(project.to_path_buf())
        .chain(
            spaces
                .iter()
                .filter(|space| !cfg!(windows) || space.status == SpaceReadiness::Ready)
                .filter_map(|space| normalize_existing_or_lexical(&space.path))
                .filter(|path| !cfg!(windows) || (path.starts_with(project) && path.is_dir())),
        )
        .collect()
}

pub(super) fn load_child_spaces(project: &Path) -> Result<Vec<ProjectChild>, AppError> {
    match list_project_children(project).map_err(AppError::from) {
        Ok(spaces) => Ok(spaces),
        Err(AppError::FileNotFound(_)) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// The project or Space a session belongs to by its working directory.
pub(super) fn resolve_scope(
    scope_index: &ScopeIndex,
    cwd: &Path,
    home: &Path,
) -> Option<AgentSessionScope> {
    let expanded = expand_home(&cwd.to_string_lossy(), home);
    let cwd = normalize_existing_or_lexical(&expanded)?;
    scope_index.resolve(&cwd)
}

pub fn normalize_project_path(project_path: &str) -> Result<PathBuf, AppError> {
    let path = PathBuf::from(project_path);
    let normalized = fs::canonicalize(&path)
        .map_err(|_| AppError::PathNotAccessible(path.to_string_lossy().into_owned()))?;
    if !normalized.is_dir() {
        return Err(AppError::PathNotAccessible(
            normalized.to_string_lossy().into_owned(),
        ));
    }
    Ok(normalized)
}

fn scope_status(status: SpaceReadiness) -> AgentSessionScopeStatus {
    match status {
        SpaceReadiness::Ready => AgentSessionScopeStatus::Ready,
        SpaceReadiness::Missing => AgentSessionScopeStatus::Missing,
        SpaceReadiness::Broken => AgentSessionScopeStatus::Broken,
    }
}

fn expand_home(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn normalize_existing_or_lexical(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = fs::canonicalize(path) {
        return Some(canonical);
    }
    if let Some(normalized) = normalize_from_existing_ancestor(path) {
        return Some(normalized);
    }
    normalize_lexical(path)
}

fn normalize_from_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if let Ok(mut canonical) = fs::canonicalize(current) {
            for component in missing.iter().rev() {
                canonical.push(component);
            }
            return Some(canonical);
        }
        let name = current.file_name()?.to_os_string();
        missing.push(name);
        current = current.parent()?;
    }
}

fn normalize_lexical(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::CurDir => {}
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
        }
    }
    Some(out)
}

pub fn resolve_safe_cwd(session: &AgentSession, project: &Path) -> Result<String, Option<String>> {
    let raw_candidates = cwd_candidates(session);
    for raw in &raw_candidates {
        if let Some(cwd) = canonical_existing_dir(raw, project) {
            return Ok(cwd);
        }
    }

    if matches!(session.scope_status, AgentSessionScopeStatus::Ready) {
        if let Ok(project) = fs::canonicalize(project)
            && project.is_dir()
        {
            return Ok(system_path::user_facing_path(&project));
        }
    }

    Err(raw_candidates.into_iter().next())
}

fn cwd_candidates(session: &AgentSession) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(cwd) = session
        .resume_command
        .as_ref()
        .and_then(|command| command.cwd.clone())
    {
        out.push(cwd);
    }
    if let Some(cwd) = &session.cwd
        && !out.iter().any(|existing| existing == cwd)
    {
        out.push(cwd.clone());
    }
    out
}

fn canonical_existing_dir(raw: &str, project: &Path) -> Option<String> {
    let path = PathBuf::from(raw);
    let path = if path.is_absolute() {
        path
    } else {
        project.join(path)
    };
    let canonical = fs::canonicalize(path).ok()?;
    canonical
        .is_dir()
        .then(|| system_path::user_facing_path(&canonical))
}
