use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

use crate::error::AppError;

use svode_core::agent_context::model::{
    AgentContextSnapshot, AgentContextSnapshotContent, ContextItemKind,
};

#[derive(Debug, Clone)]
struct PublishedSnapshot {
    generation: u64,
    content: AgentContextSnapshotContent,
    skill_sources: HashMap<String, Arc<SkillAssociation>>,
}

/// Read authority projected from one actual published catalogue item. A
/// later publication invalidates the association before replacing it, so an
/// old source cannot resurrect even if the same folder is added again.
#[derive(Debug)]
struct SkillAssociation {
    folder: PathBuf,
    alive: watch::Sender<bool>,
}
#[derive(Clone, Debug)]
pub struct SkillReadAdmission(Arc<SkillAssociation>);
impl SkillReadAdmission {
    pub fn directory(&self) -> &Path {
        &self.0.folder
    }
    pub fn valid(&self) -> bool {
        *self.0.alive.borrow()
    }
    pub async fn invalidated(&self) {
        let mut alive = self.0.alive.subscribe();
        let _ = alive.wait_for(|alive| !*alive).await;
    }
}

#[derive(Debug, Default)]
pub struct AgentContextState {
    snapshots: Mutex<HashMap<String, PublishedSnapshot>>,
}

impl AgentContextState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn publish(
        &self,
        key: String,
        content: AgentContextSnapshotContent,
    ) -> Result<AgentContextSnapshot, AppError> {
        let mut snapshots = self
            .snapshots
            .lock()
            .map_err(|_| AppError::General("agent context snapshot lock poisoned".to_string()))?;
        let generation = match snapshots.get(&key) {
            Some(current) if current.content == content => current.generation,
            Some(current) => current.generation.saturating_add(1),
            None => 1,
        };
        let previous = snapshots.get(&key);
        let same_scope = previous.is_some_and(|snapshot| {
            snapshot.content.project_root == content.project_root
                && snapshot.content.target_root == content.target_root
        });
        let mut skill_sources = HashMap::new();
        for item in content
            .items
            .iter()
            .flat_map(|item| std::iter::once(item).chain(&item.components))
            .filter(|item| item.kind == ContextItemKind::Skill)
        {
            let Some(skill) = &item.skill else { continue };
            let folder = PathBuf::from(&skill.directory);
            let projection = previous
                .filter(|_| same_scope)
                .and_then(|snapshot| snapshot.skill_sources.get(&item.id))
                .filter(|source| source.folder == folder)
                .cloned()
                .unwrap_or_else(|| {
                    Arc::new(SkillAssociation {
                        folder,
                        alive: watch::channel(true).0,
                    })
                });
            skill_sources.insert(item.id.clone(), projection);
        }
        if let Some(previous) = previous {
            for (item, source) in &previous.skill_sources {
                if !skill_sources
                    .get(item)
                    .is_some_and(|next| Arc::ptr_eq(source, next))
                {
                    source.alive.send_replace(false);
                }
            }
        }
        snapshots.insert(
            key,
            PublishedSnapshot {
                generation,
                content: content.clone(),
                skill_sources,
            },
        );
        Ok(AgentContextSnapshot {
            generation,
            content,
        })
    }

    /// Revalidate the exact published Context item or supported file of its
    /// skill, never a caller-provided owner root or arbitrary OS path.
    pub fn native_item_path(
        &self,
        project: &Path,
        target: &Path,
        item_id: &str,
        generation: u64,
        relative: Option<&str>,
    ) -> Result<PathBuf, svode_protocol::RuntimeError> {
        use svode_core::agent_context::scanner::skill_files::{self, SkillFileKind};
        use svode_protocol::RuntimeError;
        let snapshots = self
            .snapshots
            .lock()
            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
        let snapshot = snapshots
            .values()
            .find(|snapshot| {
                snapshot.generation == generation
                    && Path::new(&snapshot.content.project_root)
                        .canonicalize()
                        .is_ok_and(|path| path == project)
                    && Path::new(&snapshot.content.target_root)
                        .canonicalize()
                        .is_ok_and(|path| path == target)
            })
            .ok_or(RuntimeError::AddressDenied)?;
        let item = snapshot
            .content
            .items
            .iter()
            .flat_map(|item| std::iter::once(item).chain(&item.components))
            .find(|item| item.id == item_id)
            .ok_or(RuntimeError::AddressDenied)?;
        let path = match relative {
            None => PathBuf::from(&item.path),
            Some(relative) => {
                let skill = item.skill.as_ref().ok_or(RuntimeError::AddressDenied)?;
                let parent = relative.rsplit_once('/').map_or("", |(parent, _)| parent);
                let branch = skill_files::list_skill_files(Path::new(&skill.directory), parent)
                    .map_err(|_| RuntimeError::AddressDenied)?;
                let file = branch
                    .files
                    .iter()
                    .find(|file| file.path == relative && file.kind != SkillFileKind::Directory)
                    .ok_or(RuntimeError::AddressDenied)?;
                PathBuf::from(&file.canonical_path)
            }
        };
        let root = Path::new(&item.owner_root)
            .canonicalize()
            .map_err(|_| RuntimeError::AddressDenied)?;
        let canonical = path
            .canonicalize()
            .map_err(|_| RuntimeError::AddressDenied)?;
        if !canonical.starts_with(root) || !canonical.is_file() {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(canonical)
    }
    /// The folder of a skill some published snapshot holds, a plugin's
    /// skill too: the only folders whose files the Context reads.
    pub fn skill_directory(&self, item_id: &str) -> Option<PathBuf> {
        let snapshots = self.snapshots.lock().ok()?;
        snapshots
            .values()
            .flat_map(|snapshot| &snapshot.content.items)
            .flat_map(|item| std::iter::once(item).chain(&item.components))
            .find(|item| item.id == item_id && item.kind == ContextItemKind::Skill)
            .and_then(|item| item.skill.as_ref())
            .map(|skill| PathBuf::from(&skill.directory))
    }

    /// Issue a proof only from the exact published Project/Space catalogue.
    /// Another snapshot containing the same inherited skill is not this
    /// source's authority.
    pub fn skill_read_admission(
        &self,
        project: &Path,
        target: &Path,
        item_id: &str,
    ) -> Option<SkillReadAdmission> {
        let snapshots = self.snapshots.lock().ok()?;
        snapshots
            .values()
            .find(|snapshot| {
                std::fs::canonicalize(&snapshot.content.project_root)
                    .is_ok_and(|path| path == project)
                    && std::fs::canonicalize(&snapshot.content.target_root)
                        .is_ok_and(|path| path == target)
            })?
            .skill_sources
            .get(item_id)
            .filter(|source| *source.alive.borrow())
            .cloned()
            .map(SkillReadAdmission)
    }

    /// Capture a handle from the exact snapshot just returned to this
    /// consumer, not a newer association that reused its display ID.
    pub fn skill_read_admissions_for_snapshot(
        &self,
        snapshot: &AgentContextSnapshot,
    ) -> HashMap<String, SkillReadAdmission> {
        let Ok(snapshots) = self.snapshots.lock() else {
            return HashMap::new();
        };
        let Some(current) = snapshots.values().find(|current| {
            current.generation == snapshot.generation && current.content == snapshot.content
        }) else {
            return HashMap::new();
        };
        current
            .skill_sources
            .iter()
            .filter(|(_, source)| *source.alive.borrow())
            .map(|(id, source)| (id.clone(), SkillReadAdmission(source.clone())))
            .collect()
    }

    pub fn targets_observing_project_path(&self, path: &Path) -> Vec<(String, String)> {
        let Ok(snapshots) = self.snapshots.lock() else {
            return Vec::new();
        };
        let mut targets = snapshots
            .values()
            .filter(|snapshot| {
                snapshot
                    .content
                    .observed_project_paths
                    .iter()
                    .any(|candidate| {
                        let candidate = Path::new(candidate);
                        path.starts_with(candidate) || candidate.starts_with(path)
                    })
            })
            .map(|snapshot| {
                (
                    snapshot.content.project_root.clone(),
                    snapshot.content.target_root.clone(),
                )
            })
            .collect::<Vec<_>>();
        targets.sort();
        targets.dedup();
        targets
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(target: &str) -> AgentContextSnapshotContent {
        AgentContextSnapshotContent {
            project_root: "/project".to_string(),
            target_root: target.to_string(),
            repository_root: "/project".to_string(),
            enabled_agents: Vec::new(),
            items: Vec::new(),
            diagnostics: Vec::new(),
            observed_project_paths: Vec::new(),
            observed_personal_paths: Vec::new(),
        }
    }

    #[test]
    fn generation_is_stable_for_equal_content_and_advances_for_changes() {
        let state = AgentContextState::new();
        let first = state.publish("key".into(), content("/project")).unwrap();
        let same = state.publish("key".into(), content("/project")).unwrap();
        let changed = state
            .publish("key".into(), content("/project/child"))
            .unwrap();

        assert_eq!(first.generation, 1);
        assert_eq!(same.generation, 1);
        assert_eq!(changed.generation, 2);
    }

    #[test]
    fn only_skills_of_published_snapshots_name_a_folder_plugin_skills_too() {
        use svode_core::agent_context::model::{
            ContextItem, ContextLocation, ContextLocationKind, ContextSkillFacts, MarkdownPreview,
            SourceHealth,
        };

        let item = |id: &str, kind, skill| ContextItem {
            id: id.to_string(),
            kind,
            name: "review".to_string(),
            description: None,
            path: "/skills/review/SKILL.md".to_string(),
            owner_root: "/skills".to_string(),
            location: ContextLocation {
                kind: ContextLocationKind::Absolute,
                path: "/skills".to_string(),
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
            skill,
            plugin: None,
            mcp: None,
            components: Vec::new(),
            icon: None,
            managed_by_svode: false,
        };
        let state = AgentContextState::new();
        let mut snapshot = content("/project");
        snapshot.items = vec![
            item(
                "skill:/skills/review",
                ContextItemKind::Skill,
                Some(ContextSkillFacts {
                    directory: "/skills/review".to_string(),
                    has_files: true,
                    license: None,
                    compatibility: None,
                    metadata: None,
                    allowed_tools: None,
                }),
            ),
            item("instruction:/AGENTS.md", ContextItemKind::Instruction, None),
        ];
        let mut plugin = item("plugin:/kit", ContextItemKind::Plugin, None);
        plugin.components = vec![item(
            "plugin:/kit#skill:/kit/skills/lint",
            ContextItemKind::Skill,
            Some(ContextSkillFacts {
                directory: "/kit/skills/lint".to_string(),
                has_files: false,
                license: None,
                compatibility: None,
                metadata: None,
                allowed_tools: None,
            }),
        )];
        snapshot.items.push(plugin);
        state.publish("key".into(), snapshot).unwrap();

        assert_eq!(
            state.skill_directory("skill:/skills/review"),
            Some(PathBuf::from("/skills/review"))
        );
        assert_eq!(
            state.skill_directory("plugin:/kit#skill:/kit/skills/lint"),
            Some(PathBuf::from("/kit/skills/lint"))
        );
        assert_eq!(state.skill_directory("plugin:/kit"), None);
        assert_eq!(state.skill_directory("instruction:/AGENTS.md"), None);
        assert_eq!(state.skill_directory("skill:/elsewhere"), None);
    }

    #[test]
    fn observed_parent_source_invalidates_every_inheriting_target() {
        let state = AgentContextState::new();
        let observed = "/project/AGENTS.md";
        for target in ["/project", "/project/inline"] {
            let mut snapshot = content(target);
            snapshot.observed_project_paths.push(observed.to_string());
            state.publish(target.to_string(), snapshot).unwrap();
        }

        assert_eq!(
            state.targets_observing_project_path(Path::new(observed)),
            vec![
                ("/project".into(), "/project".into()),
                ("/project".into(), "/project/inline".into())
            ]
        );
    }

    #[test]
    fn observed_skill_root_invalidates_nested_creation_and_parent_creation() {
        let state = AgentContextState::new();
        let mut snapshot = content("/project/inline");
        snapshot
            .observed_project_paths
            .push("/project/.agents/skills".to_string());
        state.publish("inline".to_string(), snapshot).unwrap();

        assert_eq!(
            state.targets_observing_project_path(Path::new(
                "/project/.agents/skills/review/SKILL.md"
            )),
            vec![("/project".into(), "/project/inline".into())]
        );
        assert_eq!(
            state.targets_observing_project_path(Path::new("/project/.agents")),
            vec![("/project".into(), "/project/inline".into())]
        );
    }
}
