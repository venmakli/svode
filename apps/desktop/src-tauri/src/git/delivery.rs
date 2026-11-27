//! Desktop side of the Git save/sync services: repository authorization,
//! prepared notifications and the runtime effects that follow a landed commit
//! or a successful sync. Planning, locking, staging and publication stay in
//! `svode_core::git`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tauri::{AppHandle, Manager};

use super::GitState;
use super::access::{self, RepositoryAccessState};
use svode_core::git::GitError;
use svode_core::git::cli::GitCli;
use svode_core::git::flow::{ParentPublication, SyncReport};
use svode_core::git::host::{GitHost, HostFuture};
use svode_core::git::operations::SharedError;
use svode_core::git::transfer::{TransferObserver, TransferProgress};

use svode_runtime::git::{GitSignal, GitTransferUpdate};
use svode_runtime::signals::Signal;

fn repository_projects(app: &AppHandle, repository: &Path) -> HashSet<String> {
    app.state::<crate::project_runtime::ProjectRuntimeState>()
        .projects_sharing_repository(repository)
}

pub(super) fn publish_repository_signal(
    app: &AppHandle,
    repository: &Path,
    signal: impl Fn(String) -> GitSignal,
) {
    publish_git_signal(app, repository_projects(app, repository), signal);
}

fn publish_git_signal(
    app: &AppHandle,
    projects: HashSet<String>,
    signal: impl Fn(String) -> GitSignal,
) {
    let runtime = app.state::<crate::runtime::RuntimeSignals>();
    for project in projects {
        runtime.publish(&Signal::Git(signal(project)));
    }
}

/// Also announces HEAD, refs or index changes made by an external Git process.
pub(crate) fn emit_committed(app: &AppHandle, space: &Path, repository: &Path) {
    let space_path = svode_core::system_path::user_facing_path(space);
    app.state::<crate::runtime::RuntimeSignals>()
        .publish(&Signal::Git(GitSignal::Committed {
            space_path,
            repo_path: repository.to_string_lossy().into_owned(),
        }));
}

/// Tauri-managed handle to the one Git host of this process.
pub struct GitHostState(Arc<dyn GitHost>);

impl GitHostState {
    pub fn new(app: AppHandle) -> Self {
        Self(Arc::new(DesktopGitHost {
            app,
            sync_routes: Mutex::default(),
        }))
    }

    pub(crate) fn handle(&self) -> &Arc<dyn GitHost> {
        &self.0
    }
}

pub(crate) fn host(app: &AppHandle) -> Arc<dyn GitHost> {
    app.state::<GitHostState>().0.clone()
}

pub(crate) fn runtime(app: &AppHandle) -> Arc<svode_core::git::state::GitRuntime> {
    app.state::<GitState>().runtime().clone()
}

struct DesktopGitHost {
    app: AppHandle,
    sync_routes: Mutex<SyncRoutes>,
}

#[derive(Default)]
struct PendingSync {
    count: usize,
    projects: HashSet<String>,
}

#[derive(Default)]
struct SyncRoutes(HashMap<(PathBuf, bool), PendingSync>);

impl SyncRoutes {
    fn projects(
        &mut self,
        repository: &Path,
        background: bool,
        active: bool,
        mut current: HashSet<String>,
    ) -> HashSet<String> {
        let key = (repository.to_owned(), background);
        if active {
            let pending = self.0.entry(key).or_default();
            pending.count += 1;
            pending.projects.extend(current.iter().cloned());
        } else if let Some(pending) = self.0.get_mut(&key) {
            // An independent Space can outlive its project's index. Notify
            // the project scopes that saw its start even after they close.
            current.extend(pending.projects.iter().cloned());
            pending.count -= 1;
            if pending.count == 0 {
                self.0.remove(&key);
            }
        }
        current
    }
}

/// Core reports a transfer at most four times a second, so every report
/// reaches the window.
impl TransferObserver for DesktopGitHost {
    fn transfer_progress(&self, repository: &Path, progress: Option<&TransferProgress>) {
        self.app
            .state::<crate::runtime::RuntimeSignals>()
            .publish_git_transfer(
                repository_projects(&self.app, repository),
                GitTransferUpdate {
                    repository: repository.to_string_lossy().into_owned(),
                    progress: progress.cloned(),
                },
            );
    }
}

impl DesktopGitHost {
    async fn authorize(&self, repository: &Path) -> Result<(), GitError> {
        let git_state = self.app.state::<GitState>();
        let cli = git_state.runtime().require_cli()?;
        let store = store_path(&self.app)?;
        self.app
            .state::<RepositoryAccessState>()
            .core()
            .require_mutation(&cli, repository, &store)
            .await
            .map(|_| ())
    }
}

fn store_path(app: &AppHandle) -> Result<PathBuf, GitError> {
    access::access_store_path(app).map_err(|error| GitError::General(error.to_string()))
}

impl GitHost for DesktopGitHost {
    fn authorize_repository<'a>(
        &'a self,
        repository: &'a Path,
    ) -> HostFuture<'a, Result<(), GitError>> {
        Box::pin(self.authorize(repository))
    }

    fn authorize_paths<'a>(&'a self, paths: Vec<PathBuf>) -> HostFuture<'a, Result<(), GitError>> {
        Box::pin(async move {
            let mut repositories = std::collections::HashSet::new();
            for path in paths {
                let repository = svode_core::git::access::local_repository_root(&path)?;
                if repositories.insert(repository.clone()) {
                    self.authorize(&repository).await?;
                }
            }
            Ok(())
        })
    }

    fn invalidate_repository_access<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            match self
                .app
                .state::<RepositoryAccessState>()
                .core()
                .invalidate(cli, repository)
                .await
            {
                Ok(repository_id) => {
                    access::emit_repository_access_changed(&self.app, &repository_id);
                }
                Err(error) => tracing::warn!(
                    repository = %repository.display(),
                    "failed to invalidate repository access: {error}"
                ),
            }
        })
    }

    fn record_write_evidence<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            let evidence = async {
                let store = store_path(&self.app)?;
                self.app
                    .state::<RepositoryAccessState>()
                    .core()
                    .record_writable_evidence(cli, repository, &store)
                    .await
            }
            .await;
            match evidence {
                Ok(snapshot) => {
                    access::emit_repository_access_changed(&self.app, &snapshot.repository_id)
                }
                Err(error) => {
                    tracing::warn!("failed to record repository write evidence: {error}")
                }
            }
        })
    }

    fn refresh_synced_repository<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(super::commands::refresh_synced_repository(
            &self.app, cli, repository,
        ))
    }

    fn invalidate_actor_space<'a>(&'a self, space: &'a Path) -> HostFuture<'a, ()> {
        Box::pin(super::commands::invalidate_actor_space(&self.app, space))
    }

    fn publish_commit(&self, space: &Path, repository: &Path) {
        if let Err(error) = crate::actors::invalidate_repository(&self.app, repository) {
            tracing::warn!(
                repository = %repository.display(),
                "failed to invalidate actor catalog after commit: {error}"
            );
        }
        emit_committed(&self.app, space, repository);
    }

    fn schedule_auto_sync(&self, repository: &Path) {
        super::sync_rhythm::committed(&self.app, repository);
    }

    fn content_recorded(&self, space: &Path) {
        super::auto_versions::operation(&self.app, space);
    }

    fn publish_sync_state(
        &self,
        repository: &Path,
        active: bool,
        background: bool,
        report: Option<&SyncReport>,
        error: Option<&SharedError>,
    ) {
        let synced_at = report
            .filter(|report| !active && report.synced())
            .and_then(|_| super::sync_rhythm::record_synced(&self.app, repository));
        if !active {
            // A publication may have queued LFS content or sent the queue.
            crate::storage::lfs::refresh_unsent_in_background(&self.app, repository);
        }
        let projects = repository_projects(&self.app, repository);
        let projects = self
            .sync_routes
            .lock()
            .expect("Git sync routing mutex poisoned")
            .projects(repository, background, active, projects);
        publish_git_signal(&self.app, projects, |project_path| GitSignal::SyncState {
            project_path,
            repository: repository.to_string_lossy().into_owned(),
            active,
            background,
            report: report.cloned().map(Box::new),
            error: error.cloned(),
            synced_at,
        });
    }

    fn publish_publication(
        &self,
        repository: &Path,
        child_head: &str,
        parent: Option<&ParentPublication>,
    ) {
        publish_repository_signal(&self.app, repository, |project_path| {
            GitSignal::Publication {
                project_path,
                space_path: repository.to_string_lossy().into_owned(),
                child_head: child_head.to_owned(),
                child: "published",
                parent: parent.cloned().map(Box::new),
            }
        });
    }
}

/// Deliver a landed exact-path commit and start the sync its policy allows.
pub(crate) fn publish_commit(app: &AppHandle, space: &Path, repo: &Path) {
    let host = host(app);
    host.publish_commit(space, repo);
    svode_core::git::autocommit::schedule_auto_sync(host.as_ref(), repo);
}

/// Test seam over the same order: deliver the commit, then admit the sync.
#[cfg(test)]
pub(crate) fn dispatch_commit(
    space: &Path,
    repo: &Path,
    emit: impl FnOnce(&Path, &Path),
    sync: impl FnOnce(&Path),
) {
    emit(space, repo);
    if svode_core::git::policy::effective_user_policy(repo).auto_sync {
        sync(repo);
    }
}

/// Host composition for the shared local ignore repair: resolve the runtime
/// and the host of this process, then run the core policy rollout.
pub(crate) async fn repair_scope_best_effort(app: &AppHandle, project: &Path, space: &Path) {
    svode_core::git::local_repair::repair_scope_best_effort(
        &runtime(app),
        host(app).as_ref(),
        project,
        space,
    )
    .await;
}

pub(crate) async fn require_scope_repair(
    app: &AppHandle,
    project: &Path,
    space: &Path,
) -> Result<(), crate::AppError> {
    svode_core::git::local_repair::require_scope_repair(
        &runtime(app),
        host(app).as_ref(),
        project,
        space,
    )
    .await?;
    Ok(())
}

pub(crate) async fn repair_scope(
    app: &AppHandle,
    project: &Path,
    space: &Path,
) -> Result<svode_core::git::local_repair::RepairOutcome, crate::AppError> {
    Ok(svode_core::git::local_repair::repair_scope(
        &runtime(app),
        host(app).as_ref(),
        project,
        space,
    )
    .await?)
}

pub(crate) async fn repair_project(app: &AppHandle, root: &Path) {
    svode_core::git::local_repair::repair_project(&runtime(app), host(app).as_ref(), root).await;
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;

    use super::{GitTransferUpdate, SyncRoutes};
    use svode_core::git::transfer::{TransferDirection, TransferProgress};

    /// The shape `platform/git` reads from `git:transfer`.
    #[test]
    fn a_transfer_event_names_the_repository_and_the_progress_or_its_end() {
        let progress = TransferProgress {
            direction: TransferDirection::Upload,
            file: 1,
            files: 2,
            path: "media/video.mov".into(),
            bytes: 12_582_912,
            size: 99_614_720,
        };
        let event = |progress| GitTransferUpdate {
            repository: "/projects/notes".into(),
            progress,
        };
        assert_eq!(
            serde_json::to_value(event(Some(progress))).unwrap(),
            serde_json::json!({
                "repository": "/projects/notes",
                "progress": {
                    "direction": "upload",
                    "file": 1,
                    "files": 2,
                    "path": "media/video.mov",
                    "bytes": 12_582_912,
                    "size": 99_614_720,
                },
            })
        );
        assert_eq!(
            serde_json::to_value(event(None)).unwrap(),
            serde_json::json!({ "repository": "/projects/notes", "progress": null })
        );
    }

    #[test]
    fn a_child_sync_finishes_in_the_project_that_observed_its_start() {
        let mut routes = SyncRoutes::default();
        let repo = Path::new("/project/notes");
        let project_open = HashSet::from(["/project".into(), "/project/notes".into()]);
        let project_closed = HashSet::from(["/project/notes".into()]);

        assert_eq!(
            routes.projects(repo, false, true, project_open.clone()),
            project_open
        );
        assert_eq!(
            routes.projects(repo, true, false, project_closed.clone()),
            project_closed
        );
        assert_eq!(
            routes.projects(repo, false, false, project_closed.clone()),
            project_open
        );
        assert_eq!(
            routes.projects(repo, false, false, project_closed.clone()),
            project_closed
        );
    }
}
