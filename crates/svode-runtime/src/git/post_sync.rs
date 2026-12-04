//! The domain invalidations of a completed repository pull are independent
//! of whether Desktop or the headless server repaired the index.
use std::path::Path;

use crate::{git::GitSignal, project_runtime::ProjectRuntime, signals::Signal};
use svode_core::{
    index::IndexKey,
    routines::model::{RoutineInvalidationPayload, RoutineOwnerKind},
    system_path::user_facing_path,
};

pub async fn signals(
    projects: &ProjectRuntime,
    key: &IndexKey,
    repository: &Path,
    changed: &[String],
) -> Vec<Signal> {
    let mut signals = Vec::new();
    for relative in changed {
        let normalized = relative.replace('\\', "/");
        for suffix in ["/.svode/agent-actors.json", "/.svode/local.json"] {
            if let Some(owner) = normalized.strip_suffix(suffix) {
                signals.extend(
                    projects
                        .agent_actor_invalidation_signals(key.project(), &repository.join(owner)),
                );
            }
        }
        if matches!(
            normalized.as_str(),
            ".svode/agent-actors.json" | ".svode/local.json"
        ) {
            signals.extend(projects.agent_actor_invalidation_signals(key.project(), repository));
        }
    }
    let index = projects.index();
    for owner_key in index.keys_for_project(key.project()).await {
        let Ok(space_path) = index.dir_for_key(&owner_key).await else {
            continue;
        };
        let Ok(relative_space) = space_path.strip_prefix(repository) else {
            continue;
        };
        let prefix = relative_space.to_string_lossy().replace('\\', "/");
        for relative in changed {
            let relative = relative.replace('\\', "/");
            let within_space = if prefix.is_empty() {
                relative.as_str()
            } else if let Some(within) = relative.strip_prefix(&format!("{prefix}/")) {
                within
            } else {
                continue;
            };
            let Some(owner_path) =
                svode_core::routines::parser::definition_file_owner_path(within_space)
            else {
                continue;
            };
            signals.push(Signal::routine(RoutineInvalidationPayload {
                project_path: user_facing_path(key.project()),
                space_path: user_facing_path(&space_path),
                owner_kind: RoutineOwnerKind::for_owner_path(
                    &owner_path,
                    matches!(owner_key, IndexKey::Root(_)),
                ),
                owner_path,
            }));
        }
    }
    let (project_path, space_id) = match key {
        IndexKey::Root(project) => (user_facing_path(project), None),
        IndexKey::Space { project, space_id } => {
            (user_facing_path(project), Some(space_id.clone()))
        }
    };
    signals.push(Signal::Git(GitSignal::SpaceSynced {
        project_path,
        space_id,
    }));
    signals
}
