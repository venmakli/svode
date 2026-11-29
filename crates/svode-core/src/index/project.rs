use std::collections::HashSet;
use std::path::Path;

use super::IndexKey;
use super::resolver::SpaceStatus;
use super::resolver::{ProjectSpacesCache, child_space_name};
use super::state::IndexRuntimeState;
use crate::page::PageSourceError;

/// A Space `spaces` on disk lists and the runtime does not serve yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedSpace {
    pub id: String,
    pub folder: String,
    pub status: SpaceStatus,
}

/// A served Space whose status on disk changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedSpace {
    pub id: String,
    pub folder: String,
    pub old: SpaceStatus,
    pub new: SpaceStatus,
}

/// The difference between `spaces` on disk and the Spaces a runtime serves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpacesChange {
    pub added: Vec<AddedSpace>,
    pub removed: Vec<String>,
    pub changed: Vec<ChangedSpace>,
}

impl SpacesChange {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    /// A Space folder joined or left the project.
    pub fn moves_folders(&self) -> bool {
        !self.added.is_empty() || !self.removed.is_empty()
    }
}

impl IndexRuntimeState {
    pub async fn invalidate_project_backlinks(&self, project: &Path) {
        let keys = self.keys_for_project(project).await;
        self.invalidate_backlinks_for(&keys).await;
    }

    pub async fn open_project(
        &self,
        project: &Path,
    ) -> Result<(Vec<IndexKey>, HashSet<IndexKey>), PageSourceError> {
        let cache = ProjectSpacesCache::from_project(project)?;
        let ready_ids: Vec<String> = cache
            .status_by_id
            .iter()
            .filter(|(_, s)| matches!(s, SpaceStatus::Ready))
            .map(|(id, _)| id.clone())
            .collect();

        // Drop any pools previously associated with this project before we
        // overwrite the cache (re-open after reconfig, etc.).
        let closed = self.close_project(project).await;

        self.replace_project_cache(project, cache).await;
        self.invalidate_project_backlinks(project).await;

        let mut keys: Vec<IndexKey> = vec![IndexKey::Root(project.to_path_buf())];
        for space_id in &ready_ids {
            keys.push(IndexKey::Space {
                project: project.to_path_buf(),
                space_id: space_id.clone(),
            });
        }

        // Eagerly open pools so subsequent IPCs see them.
        for key in &keys {
            if let Err(e) = self.get_or_create(key).await {
                tracing::warn!("open pool failed for {:?}: {e}", key);
            }
        }

        Ok((keys, closed))
    }

    /// Handle `space:added`. Refreshes the resolver cache, opens the pool,
    /// schedules a `full_reindex`. No-op if `status != Ready` (pool stays
    /// closed, status_by_id records the ghost state for resolver errors).
    async fn on_space_added(
        &self,
        project: &Path,
        space_id: &str,
        folder_name: &str,
        status: SpaceStatus,
    ) -> Option<IndexKey> {
        let display = matches!(status, SpaceStatus::Ready)
            .then(|| child_space_name(&project.join(folder_name), folder_name));
        self.upsert_space(project, space_id, folder_name, status, display)
            .await;
        self.invalidate_project_backlinks(project).await;

        if !matches!(status, SpaceStatus::Ready) {
            return None;
        }

        let key = IndexKey::Space {
            project: project.to_path_buf(),
            space_id: space_id.to_string(),
        };
        if let Err(e) = self.get_or_create(&key).await {
            tracing::warn!("on_space_added: get_or_create failed: {e}");
            return None;
        }
        Some(key)
    }

    /// Handle `space:removed`. Drops cache + pool. Idempotent: ghost-state
    /// removals never had a pool open.
    async fn on_space_removed(&self, project: &Path, space_id: &str) {
        self.remove_space(project, space_id).await;
        self.invalidate_project_backlinks(project).await;
        let key = IndexKey::Space {
            project: project.to_path_buf(),
            space_id: space_id.to_string(),
        };
        self.close_key(&key).await;
    }

    /// Handle `space:status_changed`. ready ↔ missing/broken transitions
    /// open/close the pool to match.
    async fn on_space_status_changed(
        &self,
        project: &Path,
        space_id: &str,
        new_status: SpaceStatus,
    ) -> Option<IndexKey> {
        let display = if matches!(new_status, SpaceStatus::Ready) {
            self.folder_for_space(project, space_id)
                .await
                .map(|folder| child_space_name(&project.join(&folder), &folder))
        } else {
            None
        };
        self.change_space_status(project, space_id, new_status, display)
            .await;
        self.invalidate_project_backlinks(project).await;
        let key = IndexKey::Space {
            project: project.to_path_buf(),
            space_id: space_id.to_string(),
        };
        match new_status {
            SpaceStatus::Ready => {
                if let Err(e) = self.get_or_create(&key).await {
                    tracing::warn!("status_changed→Ready: get_or_create failed: {e}");
                    return None;
                }
                Some(key)
            }
            SpaceStatus::Missing | SpaceStatus::Broken => {
                self.close_key(&key).await;
                None
            }
        }
    }

    /// How the `spaces` of `project` on disk differ from the Spaces this
    /// runtime serves: added ones, departed ones and status changes. A
    /// project this runtime does not serve has no change. An unreadable
    /// config is an error and leaves the served Spaces as they are.
    pub async fn spaces_change(&self, project: &Path) -> Result<SpacesChange, PageSourceError> {
        let known = {
            let cache = self.spaces_cache.lock().await;
            let Some(item) = cache.get(project) else {
                return Ok(SpacesChange::default());
            };
            item.status_by_id.clone()
        };
        let fresh = ProjectSpacesCache::from_project(project)?;
        let mut change = SpacesChange::default();
        for (id, status) in &fresh.status_by_id {
            match known.get(id) {
                None => change.added.push(AddedSpace {
                    id: id.clone(),
                    folder: fresh.folder_by_id.get(id).cloned().unwrap_or_default(),
                    status: *status,
                }),
                Some(old) if old != status => change.changed.push(ChangedSpace {
                    id: id.clone(),
                    folder: fresh.folder_by_id.get(id).cloned().unwrap_or_default(),
                    old: *old,
                    new: *status,
                }),
                _ => {}
            }
        }
        change.removed = known
            .keys()
            .filter(|id| !fresh.status_by_id.contains_key(*id))
            .cloned()
            .collect();
        change.added.sort_by(|a, b| a.id.cmp(&b.id));
        change.changed.sort_by(|a, b| a.id.cmp(&b.id));
        change.removed.sort();
        Ok(change)
    }

    /// Applies `change` to the resolver cache and the pools: opens the pools
    /// of new ready Spaces, closes departed ones, follows status changes and
    /// returns the pools to rebuild. When the set of Space folders changed,
    /// the root rebuilds too, so the pages of a folder that became a Space
    /// leave the root index and those of a departed Space return to it.
    pub async fn apply_spaces_change(
        &self,
        project: &Path,
        change: &SpacesChange,
    ) -> Vec<IndexKey> {
        let mut rebuild = Vec::new();
        for id in &change.removed {
            self.on_space_removed(project, id).await;
        }
        for space in &change.added {
            if let Some(key) = self
                .on_space_added(project, &space.id, &space.folder, space.status)
                .await
            {
                rebuild.push(key);
            }
        }
        for space in &change.changed {
            if let Some(key) = self
                .on_space_status_changed(project, &space.id, space.new)
                .await
            {
                rebuild.push(key);
            }
        }
        if change.moves_folders() {
            rebuild.push(IndexKey::Root(project.to_path_buf()));
        }
        self.invalidate_project_backlinks(project).await;
        rebuild
    }
}
