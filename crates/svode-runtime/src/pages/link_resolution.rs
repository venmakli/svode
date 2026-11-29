use std::path::{Component, Path, PathBuf};

use svode_core::{
    git::path::{RootMode, normalize_repo_relative},
    index::{
        IndexKey,
        backlinks::{is_external_or_anchor_url, markdown_url_path},
        resolver::SpaceStatus,
        state::IndexRuntimeState,
    },
    system_path,
};

use super::ResolvedDocLink;
use crate::error::AppError;

fn normalize_abs_path(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::CurDir => {}
            Component::Normal(s) => out.push(s),
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
        }
    }
    Some(out)
}

pub async fn resolve_doc_link(
    index: &IndexRuntimeState,
    project: &Path,
    source_space_id: Option<&str>,
    source_path: &str,
    url: &str,
) -> Result<ResolvedDocLink, AppError> {
    if is_external_or_anchor_url(url) {
        return Ok(ResolvedDocLink {
            target_space_id: source_space_id.map(ToString::to_string),
            target_space_path: None,
            target_path: None,
            status: "external".to_string(),
            exists: false,
            space_name: String::new(),
        });
    }
    resolve_doc_link_path(
        index,
        project,
        source_space_id,
        source_path,
        &markdown_url_path(url),
    )
    .await
}

/// Resolve a link path returned by the link parser, which is already
/// percent-decoded and must not be decoded again.
pub async fn resolve_doc_link_path(
    index: &IndexRuntimeState,
    project: &Path,
    source_space_id: Option<&str>,
    source_path: &str,
    target_link: &str,
) -> Result<ResolvedDocLink, AppError> {
    let source_key = index
        .key_for_project_space_id(project, source_space_id)
        .await?;
    let source_dir = index.dir_for_key(&source_key).await?;
    let source_rel = normalize_repo_relative(source_path, RootMode::Reject)?;
    let source_parent_rel = Path::new(&source_rel).parent().unwrap_or(Path::new(""));
    let source_parent_abs = source_dir.join(source_parent_rel);
    let Some(target_abs) = normalize_abs_path(&source_parent_abs.join(target_link)) else {
        return Ok(ResolvedDocLink {
            target_space_id: None,
            target_space_path: None,
            target_path: None,
            status: "broken".to_string(),
            exists: false,
            space_name: String::new(),
        });
    };
    if !target_abs.starts_with(project) {
        return Ok(ResolvedDocLink {
            target_space_id: None,
            target_space_path: None,
            target_path: None,
            status: "broken".to_string(),
            exists: false,
            space_name: String::new(),
        });
    }

    let rel = target_abs.strip_prefix(project).map_err(|_| {
        AppError::Index(format!(
            "path outside project root: {}",
            target_abs.display()
        ))
    })?;
    let segments: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str().map(ToString::to_string),
            _ => None,
        })
        .collect();
    if segments.is_empty() {
        return Ok(ResolvedDocLink {
            target_space_id: None,
            target_space_path: Some(system_path::user_facing_path(project)),
            target_path: None,
            status: "broken".to_string(),
            exists: false,
            space_name: index
                .space_name(&IndexKey::Root(project.to_path_buf()))
                .await,
        });
    }

    let cache_guard = index.spaces_cache.lock().await;
    let cache = cache_guard.get(project).cloned().unwrap_or_default();
    drop(cache_guard);

    if let Some(space_id) = cache.by_folder.get(&segments[0]) {
        let folder = &segments[0];
        let target = segments[1..].join("/");
        let target_rel = normalize_repo_relative(&target, RootMode::Reject)
            .unwrap_or_else(|_| target.replace('\\', "/"));
        let status = cache
            .status_by_id
            .get(space_id)
            .copied()
            .unwrap_or(SpaceStatus::Broken);
        let target_space_path = project.join(folder);
        let space_name = cache
            .name_by_id
            .get(space_id)
            .cloned()
            .unwrap_or_else(|| folder.clone());
        let exists = matches!(status, SpaceStatus::Ready)
            && !target_rel.is_empty()
            && target_space_path.join(&target_rel).exists();
        let status = match status {
            SpaceStatus::Ready => "ready",
            SpaceStatus::Missing => "missing",
            SpaceStatus::Broken => "broken",
        };
        return Ok(ResolvedDocLink {
            target_space_id: Some(space_id.clone()),
            target_space_path: Some(system_path::user_facing_path(&target_space_path)),
            target_path: Some(target_rel),
            status: status.to_string(),
            exists,
            space_name,
        });
    }

    let target_rel = normalize_repo_relative(&segments.join("/"), RootMode::Reject)?;
    let exists = target_abs.exists();
    Ok(ResolvedDocLink {
        target_space_id: None,
        target_space_path: Some(system_path::user_facing_path(project)),
        target_path: Some(target_rel),
        status: "ready".to_string(),
        exists,
        space_name: cache.root_name,
    })
}
