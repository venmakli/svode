use std::path::PathBuf;

use tauri::State;

use crate::media::MediaSourceState;
use crate::media::commands::{MediaSourceSessionDescriptor, issue_local_media_source};
use svode_core::agent_context::scanner::skill_files::{self, SkillFileKind};
use svode_runtime::agent_context::state::AgentContextState;
use svode_runtime::content_source::media::MediaSourceError;

/// A media capability for a file of a skill folder, resolved inside it.
#[tauri::command]
pub(crate) fn agent_context_create_skill_media_source(
    state: State<'_, AgentContextState>,
    media: State<'_, MediaSourceState>,
    item_id: String,
    path: String,
) -> Result<MediaSourceSessionDescriptor, MediaSourceError> {
    let file = skill_file(&state, &item_id, &path, SkillFileKind::Media)
        .ok_or(MediaSourceError::SourceUnavailable)?;
    let inspected = svode_runtime::content_source::media::inspect_local_media_source(&file)?;
    if inspected.descriptor.family == svode_runtime::content_source::media::MediaFamily::Image {
        return Err(MediaSourceError::UnsupportedFormat);
    }
    issue_local_media_source(&media, &file)
}

/// The canonical file of `kind` at `path` inside the folder of a published
/// skill; nothing outside it.
fn skill_file(
    state: &AgentContextState,
    item_id: &str,
    path: &str,
    kind: SkillFileKind,
) -> Option<PathBuf> {
    let directory = state.skill_directory(item_id)?;
    skill_files::resolve_skill_file(&directory, path, kind).ok()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use svode_core::agent_context::model::{
        AgentContextSnapshotContent, ContextItem, ContextItemKind, ContextLocation,
        ContextLocationKind, ContextSkillFacts, MarkdownPreview, SourceHealth,
    };
    use svode_runtime::content_source::document::inspect_local_document_source;

    fn published_skill(directory: &std::path::Path) -> AgentContextState {
        let item = ContextItem {
            id: "skill:review".to_string(),
            kind: ContextItemKind::Skill,
            name: "review".to_string(),
            description: None,
            path: directory.join("SKILL.md").to_string_lossy().into_owned(),
            owner_root: directory.to_string_lossy().into_owned(),
            location: ContextLocation {
                kind: ContextLocationKind::Absolute,
                path: String::new(),
            },
            modified_at: None,
            health: SourceHealth::Normal,
            health_reasons: Vec::new(),
            providers: Vec::new(),
            unapplied: None,
            idle_readers: Vec::new(),
            rejections: Vec::new(),
            sources: Vec::new(),
            preview: MarkdownPreview {
                markdown: String::new(),
                truncated: false,
                bytes_read: 0,
                total_bytes: 0,
            },
            references: Vec::new(),
            skill: Some(ContextSkillFacts {
                directory: directory.to_string_lossy().into_owned(),
                has_files: true,
                license: None,
                compatibility: None,
                metadata: None,
                allowed_tools: None,
            }),
            plugin: None,
            mcp: None,
            components: Vec::new(),
            icon: None,
            managed_by_svode: false,
        };
        let state = AgentContextState::new();
        state
            .publish(
                "key".to_string(),
                AgentContextSnapshotContent {
                    project_root: "/project".to_string(),
                    target_root: "/project".to_string(),
                    repository_root: "/project".to_string(),
                    enabled_agents: Vec::new(),
                    items: vec![item],
                    diagnostics: Vec::new(),
                    observed_project_paths: Vec::new(),
                    observed_personal_paths: Vec::new(),
                },
            )
            .unwrap();
        state
    }

    #[test]
    fn skill_documents_and_media_resolve_only_inside_a_published_skill_folder() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let skill = base.join("review");
        fs::create_dir_all(skill.join("assets")).unwrap();
        fs::write(skill.join("SKILL.md"), "body").unwrap();
        fs::write(skill.join("assets/guide.pdf"), b"%PDF").unwrap();
        fs::write(skill.join("assets/logo.png"), b"png").unwrap();
        fs::write(base.join("outside.pdf"), b"%PDF").unwrap();
        let state = published_skill(&skill);

        let guide = skill_file(
            &state,
            "skill:review",
            "assets/guide.pdf",
            SkillFileKind::Document,
        )
        .unwrap();
        assert_eq!(guide, skill.join("assets/guide.pdf"));
        assert!(inspect_local_document_source(&guide).is_ok());
        assert!(
            skill_file(
                &state,
                "skill:review",
                "assets/logo.png",
                SkillFileKind::Media
            )
            .is_some()
        );
        for path in [
            "../outside.pdf",
            "assets/../../outside.pdf",
            base.join("outside.pdf").to_str().unwrap(),
            "assets/logo.png",
        ] {
            assert!(
                skill_file(&state, "skill:review", path, SkillFileKind::Document).is_none(),
                "{path}"
            );
        }
        assert!(
            skill_file(
                &state,
                "skill:other",
                "assets/guide.pdf",
                SkillFileKind::Document
            )
            .is_none()
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(base.join("outside.pdf"), skill.join("assets/escape.pdf"))
                .unwrap();
            std::os::unix::fs::symlink(&base, skill.join("parent")).unwrap();
            for path in ["assets/escape.pdf", "parent/outside.pdf"] {
                assert!(
                    skill_file(&state, "skill:review", path, SkillFileKind::Document).is_none(),
                    "{path}"
                );
            }
        }
    }
}
