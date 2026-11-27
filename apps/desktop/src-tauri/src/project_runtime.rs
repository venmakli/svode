use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use svode_runtime::signals::{ProjectSignal, Signal};
use tauri::{AppHandle, Manager};
use tokio::sync::Semaphore;

use crate::AppError;
use crate::index::update::IndexUpdateState;
use crate::index::{IndexKey, IndexState, SpacesChange};
use crate::project_sessions::ProjectSessions;
use crate::routines::RoutineStoreState;
use crate::runtime::RuntimeSignals;
use crate::space::types::SpaceStatus;
use svode_core::system_path;

#[derive(Default)]
pub struct ProjectRuntimeState {
    /// The root stays served when its config or index cannot be opened.
    served_roots: Mutex<HashSet<PathBuf>>,
    index_tasks: Mutex<HashMap<IndexKey, tauri::async_runtime::JoinHandle<()>>>,
    /// One reconciliation of `spaces` at a time, so a change observed twice
    /// applies once.
    spaces: tokio::sync::Mutex<()>,
}

#[cfg(test)]
#[path = "project_runtime_spaces_tests.rs"]
mod spaces_tests;

#[cfg(test)]
mod tests {
    use std::future::pending;

    use tokio::sync::oneshot;

    use super::*;

    struct DropSignal(Option<oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    fn pending_task() -> (tauri::async_runtime::JoinHandle<()>, oneshot::Receiver<()>) {
        let (sender, receiver) = oneshot::channel();
        // Created before spawning so an abort before the first poll still
        // signals: the task runs on the Tauri runtime, not the test's.
        let signal = DropSignal(Some(sender));
        let task = tauri::async_runtime::spawn(async move {
            let _signal = signal;
            pending::<()>().await;
        });
        (task, receiver)
    }

    #[tokio::test]
    async fn replacing_and_closing_runtime_tasks_is_owner_scoped() {
        let runtime = ProjectRuntimeState::new();
        let first_project = PathBuf::from("/first");
        let second_project = PathBuf::from("/second");
        let first_key = IndexKey::Root(first_project.clone());
        let second_key = IndexKey::Root(second_project.clone());

        let (first, first_stopped) = pending_task();
        runtime.replace_index_task(first_key.clone(), first);
        tokio::task::yield_now().await;
        let (replacement, replacement_stopped) = pending_task();
        runtime.replace_index_task(first_key, replacement);
        tokio::task::yield_now().await;
        first_stopped.await.unwrap();

        let (other, mut other_stopped) = pending_task();
        runtime.replace_index_task(second_key, other);
        tokio::task::yield_now().await;
        runtime.stop_project_index_tasks(&first_project);
        replacement_stopped.await.unwrap();
        assert!(other_stopped.try_recv().is_err());

        runtime.stop_project_index_tasks(&second_project);
        other_stopped.await.unwrap();
    }
}

const REINDEX_PARALLELISM: usize = 4;

impl ProjectRuntimeState {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn open_project(
        &self,
        app: &AppHandle,
        project_path: PathBuf,
    ) -> Result<(), AppError> {
        self.stop_project_index_tasks(&project_path);
        crate::git::delivery::repair_project(app, &project_path).await;
        let index_state = app.state::<IndexState>();
        let prepared = index_state.open_project(&project_path).await;
        self.served_roots
            .lock()
            .expect("served projects mutex poisoned")
            .insert(project_path.clone());
        // The window runtime serves the project from now on; its bridge
        // session, if any, hands over after the requests still using it.
        app.state::<ProjectSessions>().close(&project_path).await;
        if prepared.is_ok() {
            let routine_stores = app.state::<Arc<RoutineStoreState>>();
            for key in index_state.keys_for_project(&project_path).await {
                let dir = index_state.dir_for_key(&key).await?;
                if let Err(error) = routine_stores.get_or_create(&key, &dir).await {
                    tracing::warn!(?key, "open routines pool failed: {error}");
                }
            }
        }
        let keys = prepared?;
        self.spawn_reconciliation(app, keys);
        // A Space created while the project was closed gets its creation
        // commit now (05 «Коммиты создания» n. 2).
        spawn_space_creation_commits(app, &project_path);
        Ok(())
    }

    /// Stops the runtime of a project a window no longer serves. Its Routine
    /// scheduler and operational stores keep running for every project in
    /// the list (Stage 10 `09`, Routines of every project).
    pub async fn close_project(&self, app: &AppHandle, project_path: &Path) {
        self.served_roots
            .lock()
            .expect("served projects mutex poisoned")
            .remove(project_path);
        self.stop_project_index_tasks(project_path);
        app.state::<IndexState>().close_project(project_path).await;
        app.state::<ProjectSessions>().close(project_path).await;
    }

    pub(crate) fn project_for_path(&self, path: &Path) -> Option<PathBuf> {
        let path = system_path::user_facing_path(path);
        let path = Path::new(&path);
        self.served_roots
            .lock()
            .expect("served projects mutex poisoned")
            .iter()
            .filter(|root| path.starts_with(Path::new(&system_path::user_facing_path(root))))
            .max_by_key(|root| root.components().count())
            .cloned()
    }

    /// A Space may use the root Git repository or have its own checkout.
    /// Catalog consumers keep the resolved repository identity as their filter.
    pub(crate) fn projects_sharing_repository(&self, repository: &Path) -> HashSet<String> {
        let repository = system_path::user_facing_path(repository);
        let repo_path = Path::new(&repository);
        let mut projects = self
            .served_roots
            .lock()
            .expect("served projects mutex poisoned")
            .iter()
            .map(|root| system_path::user_facing_path(root))
            .filter(|root| {
                let root = Path::new(root);
                repo_path.starts_with(root) || root.starts_with(repo_path)
            })
            .collect::<HashSet<_>>();
        // A registered root can be read before runtime opens its index.
        projects.insert(repository);
        projects
    }

    /// Brings the runtime of an open project in line with `spaces` in its
    /// root config on disk (Stage 11 05 «Открытый Desktop следует `spaces`
    /// на диске»): the pools of the index and Routines, the local Git policy
    /// of ready Space repositories and the Space lists of the window. The
    /// same reconciliation follows the window's own Space operations, a root
    /// pull and a change by another process, so a change applies once: a
    /// second observation of it finds nothing to do. An unreadable config is
    /// an error and leaves the served Spaces as they are.
    pub async fn reconcile_spaces(
        &self,
        app: &AppHandle,
        project: &Path,
    ) -> Result<SpacesChange, AppError> {
        self.reconcile_spaces_with(
            &app.state::<IndexState>(),
            &app.state::<Arc<RoutineStoreState>>(),
            project,
            &WindowSpacesEffects { app, runtime: self },
        )
        .await
    }

    /// Picks up a change of `spaces` the window did not make itself: another
    /// process, a change outside Svode or a pull. A Space it added gets its
    /// creation commit (05 «Коммиты создания» n. 2).
    pub async fn pick_up_spaces(
        &self,
        app: &AppHandle,
        project: &Path,
    ) -> Result<SpacesChange, AppError> {
        self.pick_up_spaces_with(
            &app.state::<IndexState>(),
            &app.state::<Arc<RoutineStoreState>>(),
            project,
            &WindowSpacesEffects { app, runtime: self },
        )
        .await
    }

    pub(crate) async fn reconcile_spaces_with(
        &self,
        index_state: &IndexState,
        routine_stores: &RoutineStoreState,
        project: &Path,
        effects: &impl SpacesEffects,
    ) -> Result<SpacesChange, AppError> {
        let _spaces = self.spaces.lock().await;
        let change = index_state.spaces_change(project).await?;
        if change.is_empty() {
            return Ok(change);
        }
        for dir in change_ready_dirs(project, &change) {
            effects.repair_scope(project, &dir).await;
        }
        for key in change_departed_keys(project, &change) {
            self.stop_index_task(&key);
        }
        let rebuild = index_state.apply_spaces_change(project, &change).await;
        if let Err(error) = routine_stores.reconcile_project(index_state, project).await {
            tracing::warn!("routine pools did not follow the spaces of the project: {error}");
        }
        for space in &change.changed {
            if matches!(space.new, SpaceStatus::Missing | SpaceStatus::Broken) {
                effects
                    .space_unready(IndexKey::Space {
                        project: project.to_path_buf(),
                        space_id: space.id.clone(),
                    })
                    .await;
            }
        }
        for key in rebuild {
            effects.rebuild(key);
        }
        for signal in space_events(project, &change) {
            effects.publish(signal);
        }
        Ok(change)
    }

    pub(crate) async fn pick_up_spaces_with(
        &self,
        index_state: &IndexState,
        routine_stores: &RoutineStoreState,
        project: &Path,
        effects: &impl SpacesEffects,
    ) -> Result<SpacesChange, AppError> {
        let change = self
            .reconcile_spaces_with(index_state, routine_stores, project, effects)
            .await?;
        if !change.added.is_empty() {
            effects.commit_creations(project);
        }
        Ok(change)
    }

    pub async fn refresh_after_root_pull(
        &self,
        app: &AppHandle,
        project: &Path,
    ) -> Result<(), AppError> {
        self.stop_project_index_tasks(project);
        crate::git::delivery::repair_project(app, project).await;
        self.pick_up_spaces(app, project).await.map(|_| ())
    }

    fn spawn_reconciliation(&self, app: &AppHandle, keys: Vec<IndexKey>) {
        let semaphore = Arc::new(Semaphore::new(REINDEX_PARALLELISM));
        for key in keys {
            let app = app.clone();
            let semaphore = semaphore.clone();
            let task_key = key.clone();
            let task = tauri::async_runtime::spawn(async move {
                let Ok(_permit) = semaphore.acquire_owned().await else {
                    return;
                };
                let index_state = app.state::<IndexState>();
                let updates = app.state::<IndexUpdateState>();
                if let Err(error) = updates.run_reconciliation(&index_state, &key).await {
                    tracing::warn!(?key, "background reconciliation failed: {error}");
                }
            });
            self.replace_index_task(task_key, task);
        }
    }

    fn spawn_full_reindex(&self, app: &AppHandle, key: IndexKey) {
        let app = app.clone();
        let task_key = key.clone();
        let task = tauri::async_runtime::spawn(async move {
            let index_state = app.state::<IndexState>();
            let updates = app.state::<IndexUpdateState>();
            if let Err(error) =
                crate::index::service::repair_space(&index_state, &updates, &key).await
            {
                tracing::warn!(?key, "background full reindex failed: {error}");
            }
        });
        self.replace_index_task(task_key, task);
    }

    fn replace_index_task(&self, key: IndexKey, task: tauri::async_runtime::JoinHandle<()>) {
        let mut tasks = self
            .index_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(previous) = tasks.insert(key, task) {
            previous.abort();
        }
    }

    fn stop_index_task(&self, key: &IndexKey) {
        if let Some(task) = self
            .index_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(key)
        {
            task.abort();
        }
    }

    fn stop_project_index_tasks(&self, project: &Path) {
        let mut tasks = self
            .index_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let keys = tasks
            .keys()
            .filter(|key| key.project() == project)
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            if let Some(task) = tasks.remove(&key) {
                task.abort();
            }
        }
    }
}

/// What only the window process does when the Spaces of an open project
/// change: the local Git policy of a ready Space repository, the background
/// rebuild of a pool, the LFS state of a Space that is no longer ready, the
/// window events and the creation commit of a picked-up Space.
pub(crate) trait SpacesEffects {
    fn repair_scope(&self, project: &Path, dir: &Path) -> impl Future<Output = ()> + Send;
    fn rebuild(&self, key: IndexKey);
    fn space_unready(&self, key: IndexKey) -> impl Future<Output = ()> + Send;
    fn publish(&self, signal: ProjectSignal);
    fn commit_creations(&self, project: &Path);
}

struct WindowSpacesEffects<'a> {
    app: &'a AppHandle,
    runtime: &'a ProjectRuntimeState,
}

impl SpacesEffects for WindowSpacesEffects<'_> {
    async fn repair_scope(&self, project: &Path, dir: &Path) {
        crate::git::delivery::repair_scope_best_effort(self.app, project, dir).await;
    }

    fn rebuild(&self, key: IndexKey) {
        self.runtime.spawn_full_reindex(self.app, key);
    }

    async fn space_unready(&self, key: IndexKey) {
        self.app
            .state::<IndexState>()
            .set_lfs_state_with(
                self.app,
                &key,
                svode_core::storage::lfs::LfsState::NotApplicable,
            )
            .await;
    }

    fn publish(&self, signal: ProjectSignal) {
        self.app
            .state::<RuntimeSignals>()
            .publish(&Signal::Project(signal));
    }

    fn commit_creations(&self, project: &Path) {
        spawn_space_creation_commits(self.app, project);
    }
}

fn spawn_space_creation_commits(app: &AppHandle, project: &Path) {
    let app = app.clone();
    let project = project.to_path_buf();
    tauri::async_runtime::spawn(async move {
        crate::git::auto_versions::commit_space_creations(&app, &project).await;
    });
}

/// Directories of the Spaces `change` makes ready.
fn change_ready_dirs(project: &Path, change: &SpacesChange) -> Vec<PathBuf> {
    let added = change
        .added
        .iter()
        .filter(|space| space.status == SpaceStatus::Ready)
        .map(|space| &space.folder);
    let ready = change
        .changed
        .iter()
        .filter(|space| space.new == SpaceStatus::Ready)
        .map(|space| &space.folder);
    added
        .chain(ready)
        .map(|folder| project.join(folder))
        .collect()
}

/// Pools whose background tasks stop: departed Spaces and Spaces that are
/// no longer ready.
fn change_departed_keys(project: &Path, change: &SpacesChange) -> Vec<IndexKey> {
    let departed = change.removed.iter().cloned();
    let unready = change
        .changed
        .iter()
        .filter(|space| space.new != SpaceStatus::Ready)
        .map(|space| space.id.clone());
    departed
        .chain(unready)
        .map(|space_id| IndexKey::Space {
            project: project.to_path_buf(),
            space_id,
        })
        .collect()
}

/// Changes the interested views use to follow the project's Space list.
fn space_events(project: &Path, change: &SpacesChange) -> Vec<ProjectSignal> {
    let project_path = system_path::user_facing_path(project);
    let added = change.added.iter().map(|space| ProjectSignal::SpaceAdded {
        project_path: project_path.clone(),
        space_id: space.id.clone(),
        space_path: system_path::user_facing_path(&project.join(&space.folder)),
        status: space.status,
    });
    let removed = change
        .removed
        .iter()
        .map(|space_id| ProjectSignal::SpaceRemoved {
            project_path: project_path.clone(),
            space_id: space_id.clone(),
        });
    let changed = change
        .changed
        .iter()
        .map(|space| ProjectSignal::SpaceStatusChanged {
            project_path: project_path.clone(),
            space_id: space.id.clone(),
            old_status: space.old,
            new_status: space.new,
        });
    removed.chain(added).chain(changed).collect()
}
