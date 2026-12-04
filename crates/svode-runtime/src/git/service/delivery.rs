use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use svode_core::git::GitError;
use svode_core::git::autocommit;
use svode_core::git::cli::GitCli;
use svode_core::git::flow::{ParentPublication, SyncReport};
use svode_core::git::host::{GitHost, HostFuture};
use svode_core::git::operations::SharedError;
use svode_core::git::transfer::{TransferObserver, TransferProgress};
use svode_core::system_path::user_facing_path;

use super::{GitService, GitSignal, GitTransferUpdate};

#[derive(Default)]
struct PendingSync {
    count: usize,
    projects: HashSet<String>,
}

#[derive(Default)]
pub(super) struct SyncRoutes(HashMap<(PathBuf, bool), PendingSync>);

impl SyncRoutes {
    pub(super) fn projects(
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
            // A project that saw the start also sees the end after its index closes.
            current.extend(pending.projects.iter().cloned());
            pending.count -= 1;
            if pending.count == 0 {
                self.0.remove(&key);
            }
        }
        current
    }
}

impl GitService {
    pub(super) fn publish_repository_signal(
        &self,
        repo: &Path,
        signal: impl Fn(String) -> GitSignal,
    ) {
        for project in self
            .state
            .effects
            .project_runtime()
            .projects_sharing_repository(repo)
        {
            self.state.effects.signal(signal(project));
        }
    }

    /// HEAD, refs or index changed on disk, including changes made by Git
    /// outside the service.
    pub fn repository_changed(&self, space: &Path, repository: &Path) {
        self.state.effects.signal(GitSignal::Committed {
            space_path: user_facing_path(space),
            repo_path: repository.to_string_lossy().into_owned(),
        });
    }

    pub fn deliver_commit(&self, space: &Path, repository: &Path) {
        self.publish_commit(space, repository);
        autocommit::schedule_auto_sync(self, repository);
    }

    pub async fn repair_project(&self, root: &Path) {
        svode_core::git::local_repair::repair_project(&self.state.runtime, self, root).await;
    }

    pub async fn repair_scope_best_effort(&self, project: &Path, space: &Path) {
        svode_core::git::local_repair::repair_scope_best_effort(
            &self.state.runtime,
            self,
            project,
            space,
        )
        .await;
    }

    pub async fn require_scope_repair(&self, project: &Path, space: &Path) -> Result<(), GitError> {
        svode_core::git::local_repair::require_scope_repair(
            &self.state.runtime,
            self,
            project,
            space,
        )
        .await
        .map(|_| ())
    }

    pub async fn repair_scope(
        &self,
        project: &Path,
        space: &Path,
    ) -> Result<svode_core::git::local_repair::RepairOutcome, GitError> {
        svode_core::git::local_repair::repair_scope(&self.state.runtime, self, project, space).await
    }
}

impl TransferObserver for GitService {
    fn transfer_progress(&self, repository: &Path, progress: Option<&TransferProgress>) {
        self.state.transfers.publish(
            self.state
                .effects
                .project_runtime()
                .projects_sharing_repository(repository),
            GitTransferUpdate {
                repository: repository.to_string_lossy().into_owned(),
                progress: progress.cloned(),
            },
        );
    }
}

impl GitHost for GitService {
    fn authorize_repository<'a>(
        &'a self,
        repository: &'a Path,
    ) -> HostFuture<'a, Result<(), GitError>> {
        self.state.effects.authorize_repository(repository)
    }

    fn authorize_paths<'a>(&'a self, paths: Vec<PathBuf>) -> HostFuture<'a, Result<(), GitError>> {
        Box::pin(async move {
            let mut repositories = HashSet::new();
            for path in paths {
                let repository = svode_core::git::access::local_repository_root(&path)?;
                if repositories.insert(repository.clone()) {
                    self.authorize_repository(&repository).await?;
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
        self.state
            .effects
            .invalidate_repository_access(cli, repository)
    }

    fn record_write_evidence<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        self.state.effects.record_write_evidence(cli, repository)
    }

    fn refresh_synced_repository<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        self.state
            .effects
            .refresh_synced_repository(cli, repository)
    }

    fn invalidate_actor_space<'a>(&'a self, space: &'a Path) -> HostFuture<'a, ()> {
        self.state.effects.invalidate_actor_space(space)
    }

    fn publish_commit(&self, space: &Path, repository: &Path) {
        self.state.effects.invalidate_committed_actors(repository);
        self.repository_changed(space, repository);
    }

    fn schedule_auto_sync(&self, repository: &Path) {
        if let Some(work) = svode_core::git::version_context::VersionWork::current() {
            self.record_sync_context(repository, std::slice::from_ref(&work));
        }
        self.committed(repository);
    }

    fn record_sync_context(
        &self,
        repository: &Path,
        works: &[svode_core::git::version_context::VersionWork],
    ) {
        self.retain_sync_sources(repository, works);
    }

    fn content_recorded(&self, space: &Path) {
        self.content_operation(space);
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
            .and_then(|_| self.record_synced(repository));
        if !active {
            self.state.effects.refresh_unsent_lfs(repository);
        }
        let projects = self
            .state
            .effects
            .project_runtime()
            .projects_sharing_repository(repository);
        let targets = self
            .state
            .routes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .projects(repository, background, active, projects);
        for project_path in targets {
            self.state.effects.signal(GitSignal::SyncState {
                project_path,
                repository: repository.to_string_lossy().into_owned(),
                active,
                background,
                report: report.cloned().map(Box::new),
                error: error.cloned(),
                synced_at,
            });
        }
    }

    fn publish_publication(
        &self,
        repository: &Path,
        child_head: &str,
        parent: Option<&ParentPublication>,
    ) {
        self.publish_repository_signal(repository, |project_path| GitSignal::Publication {
            project_path,
            space_path: repository.to_string_lossy().into_owned(),
            child_head: child_head.to_owned(),
            child: "published",
            parent: parent.cloned().map(Box::new),
        });
    }
}
