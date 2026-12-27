//! Repository timing, work boundaries and notification delivery shared by
//! the embedded and standalone placements.

mod delivery;
mod sync;
mod transfers;
mod turns;
mod versions;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use svode_core::git::GitError;
use svode_core::git::autocommit::AutocommitService;
use svode_core::git::cli::GitCli;
use svode_core::git::host::{GitHost, HostFuture};
use svode_core::git::state::GitRuntime;
use svode_core::git::versions::MessageLanguage;
use tokio::runtime::Handle;

use super::{GitSignal, GitTransferUpdate};
use crate::project_runtime::ProjectRuntime;
pub use transfers::GitTransfers;

/// Effects of the hosting installation. The service owns timing, Git
/// operations and the routing of their results.
pub trait GitEffects: Send + Sync {
    fn message_language(&self) -> MessageLanguage;
    fn client_visible(&self, client: &str) -> bool;
    fn project_runtime(&self) -> &ProjectRuntime;
    /// Background work begins at the servicing runtime, not at timer creation.
    fn admit_background_work(
        &self,
        _repo: &Path,
        _operation: &str,
    ) -> Result<Option<crate::lifecycle::WorkLease>, svode_protocol::RuntimeError> {
        Ok(None)
    }
    /// A served project must not publish a physical parent outside its
    /// registered owner. Embedded operations retain their existing scope.
    fn background_project_boundary(&self, _repo: &Path) -> Option<PathBuf> {
        None
    }
    fn signal(&self, signal: GitSignal);

    fn authorize_repository<'a>(
        &'a self,
        repository: &'a Path,
    ) -> HostFuture<'a, Result<(), GitError>>;
    fn invalidate_repository_access<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()>;
    fn record_write_evidence<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()>;
    fn refresh_synced_repository<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()>;
    fn invalidate_actor_space<'a>(&'a self, space: &'a Path) -> HostFuture<'a, ()>;
    fn invalidate_committed_actors(&self, repository: &Path);
    fn refresh_unsent_lfs(&self, repository: &Path);
}

#[derive(Clone)]
pub struct GitService {
    state: Arc<Inner>,
    // A background operation keeps the publication revision at its start.
    publication_revision: Option<u64>,
}

struct Inner {
    runtime: Arc<GitRuntime>,
    identity: super::identity::IdentityState,
    credentials: super::credentials::CredentialOwner,
    effects: Box<dyn GitEffects>,
    executor: Handle,
    last_sync_store: PathBuf,
    versions: Mutex<versions::Planner>,
    sync: Mutex<sync::Schedule>,
    routes: Mutex<delivery::SyncRoutes>,
    turns: Mutex<turns::TurnJobs>,
    transfers: GitTransfers,
    closing: AtomicBool,
}

impl GitService {
    pub fn credentials(&self) -> &super::credentials::CredentialOwner {
        &self.state.credentials
    }
    pub fn new(
        runtime: Arc<GitRuntime>,
        effects: impl GitEffects + 'static,
        executor: Handle,
        config_dir: &Path,
    ) -> Self {
        Self {
            state: Arc::new(Inner {
                runtime,
                identity: Default::default(),
                credentials: Default::default(),
                effects: Box::new(effects),
                executor,
                last_sync_store: config_dir.join(svode_core::git::last_sync::LAST_SYNC_FILE),
                versions: Mutex::default(),
                sync: Mutex::default(),
                routes: Mutex::default(),
                turns: Mutex::default(),
                transfers: GitTransfers::default(),
                closing: AtomicBool::new(false),
            }),
            publication_revision: None,
        }
    }

    pub(crate) fn runtime(&self) -> &Arc<GitRuntime> {
        &self.state.runtime
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn serves_project_runtime(&self, projects: &ProjectRuntime) -> bool {
        std::ptr::eq(self.state.effects.project_runtime(), projects)
    }
    pub(crate) fn identity_state(&self) -> &super::identity::IdentityState {
        &self.state.identity
    }
    pub(crate) fn language(&self) -> MessageLanguage {
        self.state.effects.message_language()
    }
    pub(crate) fn signal(&self, signal: GitSignal) {
        self.state.effects.signal(signal)
    }

    pub fn transfers(&self) -> &GitTransfers {
        &self.state.transfers
    }

    pub fn autocommit(&self) -> AutocommitService {
        AutocommitService::new(self.state.runtime.clone(), self.host_handle())
    }

    fn with_publication_revision(&self, revision: u64) -> Self {
        Self {
            state: self.state.clone(),
            publication_revision: Some(revision),
        }
    }

    pub(crate) fn host_handle(&self) -> Arc<dyn GitHost> {
        Arc::new(self.clone())
    }

    fn closing(&self) -> bool {
        self.state.closing.load(Ordering::Acquire)
    }

    /// Pause timers whose projects stopped being served. A live turn owns
    /// its repository until its own end, independently of its observers.
    pub(crate) fn retire_project_paths(
        &self,
        departed: HashSet<PathBuf>,
        remaining: HashSet<PathBuf>,
    ) {
        let remaining: HashSet<_> = remaining
            .iter()
            .filter_map(|path| versions::repository_of(path))
            .collect();
        self.retire_repositories(
            departed
                .iter()
                .filter_map(|path| versions::repository_of(path))
                .collect::<HashSet<_>>()
                .into_iter()
                .filter(|repo| !remaining.contains(repo)),
        );
    }

    fn retire_repositories(&self, repositories: impl IntoIterator<Item = PathBuf>) {
        for repo in repositories {
            if !svode_core::git::versions::turns::holds(&repo) {
                self.retire_version_timer(&repo);
                self.retire_sync_timer(&repo);
            }
        }
    }

    pub async fn close_on_quit(&self) {
        self.state.closing.store(true, Ordering::Release);
        self.cancel_sync_timers();
        let flush = self.cancel_version_timers();
        if tokio::time::timeout(Duration::from_secs(10), async {
            self.await_turn_jobs().await;
            self.close_versions(&flush).await;
        })
        .await
        .is_err()
        {
            tracing::warn!("automatic versions on quit timed out; edits stay uncommitted");
        }
    }
}

/// Logs a failed sync with the typed publication refusal and blocked paths.
pub use sync::warn_sync_failed;

#[cfg(test)]
mod tests;
