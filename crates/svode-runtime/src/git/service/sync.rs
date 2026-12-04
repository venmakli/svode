//! Execution and observation of the repository sync rhythm.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use svode_core::git::GitError;
use svode_core::git::flow;
use svode_core::git::operations::SharedError;
use svode_core::git::ops::GitStatus;
use svode_core::git::policy::effective_user_policy;
use svode_core::git::rhythm::{self, Rhythm, Step, Trigger, Wake, Work};
use svode_core::git::version_context::{AuthorSource, VersionWork};
use tokio::task::AbortHandle;

use super::GitService;

#[derive(Default)]
pub(super) struct Schedule {
    rhythm: Rhythm,
    sources: HashMap<PathBuf, Vec<VersionWork>>,
    clients: HashMap<String, HashSet<PathBuf>>,
    timers: HashMap<PathBuf, (u64, AbortHandle)>,
    retirements: HashMap<PathBuf, Retirement>,
    revision: u64,
}

struct Retirement {
    revision: u64,
    suspended: bool,
}

impl Schedule {
    fn stop_timer(&mut self, repo: &Path) {
        if let Some((_, timer)) = self.timers.remove(repo) {
            timer.abort();
        }
    }

    fn retire(&mut self, repo: &Path) {
        self.revision += 1;
        self.retirements.insert(
            repo.to_path_buf(),
            Retirement {
                revision: self.revision,
                suspended: true,
            },
        );
        self.stop_timer(repo);
        self.rhythm.retire(repo);
        self.sources.remove(repo);
        for projects in self.clients.values_mut() {
            projects.remove(repo);
        }
        self.clients.retain(|_, projects| !projects.is_empty());
    }

    fn resume_for_request(&mut self, repo: &Path, requested_at: u64) -> bool {
        if let Some(retirement) = self.retirements.get_mut(repo) {
            if retirement.revision > requested_at {
                return false;
            }
            retirement.suspended = false;
        }
        true
    }

    fn is_retired(&self, repo: &Path) -> bool {
        self.retirements
            .get(repo)
            .is_some_and(|retirement| retirement.suspended)
    }

    fn observers(&self, repo: &Path) -> Vec<String> {
        self.clients
            .iter()
            .filter(|(_, repositories)| repositories.contains(repo))
            .map(|(client, _)| client.clone())
            .collect()
    }

    fn release(&mut self, client: &str) {
        if let Some(repositories) = self.clients.remove(client) {
            for repo in repositories {
                if !self.clients.values().any(|repos| repos.contains(&repo))
                    && self.rhythm.remove_observer(&repo)
                {
                    self.stop_timer(&repo);
                }
            }
        }
    }
}

impl GitService {
    fn plan_sync<T>(&self, plan: impl FnOnce(&mut Schedule) -> T) -> T {
        plan(
            &mut self
                .state
                .sync
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    pub(super) fn sync_revision(&self) -> u64 {
        self.plan_sync(|schedule| schedule.revision)
    }

    /// A client's open/focus or a publication intent affects one repository.
    /// With auto-sync off, focus returns the counters its fetch read.
    pub async fn sync_trigger(
        &self,
        client: Option<&str>,
        path: &Path,
        trigger: Trigger,
    ) -> Result<Option<GitStatus>, SharedError> {
        if self.closing() {
            return Ok(None);
        }
        let requested_at = self.sync_revision();
        let runtime = &self.state.runtime;
        let cli = runtime.require_cli()?;
        let repo = svode_core::git::access::resolve_repository(&cli, path).await?;
        let step = self.plan_trigger(client, &repo, trigger, requested_at);
        if step == Step::Run(Work::Fetch) {
            return flow::fetch_status(runtime, &self.host_handle(), path)
                .await
                .map(Some);
        }
        Ok(None)
    }

    fn plan_trigger(
        &self,
        client: Option<&str>,
        repo: &Path,
        trigger: Trigger,
        requested_at: u64,
    ) -> Step {
        let auto = effective_user_policy(repo).auto_sync;
        self.plan_sync(|schedule| {
            if self.closing() || !schedule.resume_for_request(repo, requested_at) {
                return Step::Nothing;
            }
            if let Some(client) = client
                && trigger != Trigger::Committed
            {
                schedule
                    .clients
                    .entry(client.to_owned())
                    .or_default()
                    .insert(repo.to_path_buf());
            }
            let step = schedule.rhythm.trigger(repo, trigger, auto, Instant::now());
            self.apply_sync(schedule, repo, step);
            step
        })
    }

    pub(super) fn retain_sync_sources(&self, repo: &Path, works: &[VersionWork]) {
        if !effective_user_policy(repo).auto_sync || works.is_empty() || self.closing() {
            return;
        }
        let Ok(repo) = svode_core::git::access::local_repository_root(repo) else {
            return;
        };
        let sources = works
            .iter()
            .map(VersionWork::continuation)
            .collect::<Vec<_>>();
        self.plan_sync(|schedule| schedule.sources.entry(repo).or_default().extend(sources));
    }

    pub(super) fn committed(&self, repo: &Path) {
        if self.closing() {
            return;
        }
        // A landed commit already has its repository. Record the intent
        // here so closing its service can cancel the pending publication.
        let requested_at = self
            .publication_revision
            .unwrap_or_else(|| self.sync_revision());
        match svode_core::git::access::local_repository_root(repo) {
            Ok(repo) => {
                self.plan_trigger(None, &repo, Trigger::Committed, requested_at);
            }
            Err(error) => tracing::warn!(kind = error.kind(), "sync after commit not planned"),
        }
    }

    pub async fn fetch_status(&self, path: &Path) -> Result<GitStatus, SharedError> {
        let runtime = &self.state.runtime;
        let cli = runtime.require_cli()?;
        let repo = svode_core::git::access::resolve_repository(&cli, path).await?;
        if self.plan_sync(|schedule| schedule.rhythm.counters(&repo, Instant::now())) {
            return flow::fetch_status(runtime, &self.host_handle(), path).await;
        }
        Ok(runtime.status(path, true).await?)
    }

    /// Detach only the queued intent this explicit sync supersedes; a new
    /// commit arriving while it runs keeps its own source.
    pub(crate) fn take_sync_sources(&self, path: &Path) -> Vec<VersionWork> {
        let Ok(repo) = svode_core::git::access::local_repository_root(path) else {
            return Vec::new();
        };
        self.plan_sync(|schedule| schedule.sources.remove(&repo).unwrap_or_default())
    }

    pub(crate) fn finish_explicit_sources(
        &self,
        path: &Path,
        queued: Vec<VersionWork>,
        result: &Result<flow::SyncReport, SharedError>,
    ) {
        match result {
            Ok(report) if report.retry_same_context() => {
                if let Some(work) = VersionWork::current() {
                    self.retain_sync_sources(path, &[work]);
                } else {
                    self.retain_sync_sources(path, &queued);
                }
            }
            Ok(_) => {}
            Err(_) => self.retain_sync_sources(path, &queued),
        }
    }

    pub async fn explicit_sync_finished(&self, path: &Path) {
        let Ok(cli) = self.state.runtime.require_cli() else {
            return;
        };
        let Ok(repo) = svode_core::git::access::resolve_repository(&cli, path).await else {
            return;
        };
        let auto = effective_user_policy(&repo).auto_sync;
        self.plan_sync(|schedule| {
            let step = schedule.rhythm.explicit(&repo, auto, Instant::now());
            if schedule.is_retired(&repo) {
                schedule.rhythm.retire(&repo);
            }
            self.apply_sync(schedule, &repo, step);
        });
    }

    pub fn release_client(&self, client: &str) {
        self.credentials().release(client);
        self.plan_sync(|schedule| schedule.release(client));
    }

    pub(super) fn retire_sync_timer(&self, repo: &Path) {
        self.plan_sync(|schedule| schedule.retire(repo));
    }

    pub(super) fn cancel_sync_timers(&self) {
        self.plan_sync(|schedule| {
            for (_, (_, timer)) in schedule.timers.drain() {
                timer.abort();
            }
            schedule.clients.clear();
            schedule.sources.clear();
        });
    }

    fn apply_sync(&self, schedule: &mut Schedule, repo: &Path, step: Step) {
        if self.closing() || schedule.is_retired(repo) {
            return;
        }
        match step {
            Step::Run(work @ (Work::Sync | Work::Integrate)) => {
                schedule.stop_timer(repo);
                let service = self.with_publication_revision(schedule.revision);
                let sources = schedule.sources.remove(repo).unwrap_or_default();
                let repo = repo.to_path_buf();
                let hold = self.state.effects.project_runtime().hold_repository(&repo);
                self.state.executor.spawn(async move {
                    let _hold = hold;
                    service.run_sync(repo, work, sources).await;
                });
            }
            Step::Arm(wake) => {
                schedule.stop_timer(repo);
                let service = self.clone();
                let task_repo = repo.to_path_buf();
                let timer = self
                    .state
                    .executor
                    .spawn(async move { service.wait_for_sync(task_repo, wake).await });
                schedule
                    .timers
                    .insert(repo.to_path_buf(), (wake.generation, timer.abort_handle()));
            }
            Step::Run(Work::Fetch) | Step::Nothing => {}
        }
    }

    async fn wait_for_sync(&self, repo: PathBuf, wake: Wake) {
        tokio::time::sleep_until(wake.at.into()).await;
        // Window visibility is queried outside the mutex, since it can need
        // the host's main thread. Recheck current observer IDs before firing.
        let visible: HashSet<_> = self
            .plan_sync(|schedule| schedule.observers(&repo))
            .into_iter()
            .filter(|client| self.state.effects.client_visible(client))
            .collect();
        let auto = effective_user_policy(&repo).auto_sync;
        self.plan_sync(|schedule| {
            if !schedule
                .timers
                .get(&repo)
                .is_some_and(|(id, _)| *id == wake.generation)
            {
                return;
            }
            schedule.timers.remove(&repo);
            let has_visible_client = schedule.clients.iter().any(|(client, repositories)| {
                visible.contains(client) && repositories.contains(&repo)
            });
            let step = schedule.rhythm.fire(
                &repo,
                wake.generation,
                has_visible_client,
                auto,
                Instant::now(),
            );
            self.apply_sync(schedule, &repo, step);
        });
    }

    async fn run_sync(&self, repo: PathBuf, work: Work, mut sources: Vec<VersionWork>) {
        let boundary = self.state.effects.background_project_boundary(&repo);
        let Ok(_work) = self
            .state
            .effects
            .admit_background_work(&repo, "background_sync")
        else {
            return;
        };
        let runtime = &self.state.runtime;
        let cli = runtime.require_cli().ok();
        let before = match &cli {
            Some(cli) => rhythm::incoming_revision(cli, &repo, work).await,
            None => None,
        };
        self.close_versions(std::slice::from_ref(&repo)).await;
        // Closing content groups may itself have registered a source while the
        // current sync was already scheduled. It is part of this operation.
        self.plan_sync(|schedule| {
            sources.extend(schedule.sources.remove(&repo).unwrap_or_default())
        });
        let parent = match &cli {
            Some(cli) => svode_core::git::branch::parent(cli, &repo)
                .await
                .ok()
                .flatten()
                .filter(|parent| {
                    boundary.as_ref().is_none_or(|root| {
                        parent.starts_with(root.canonicalize().unwrap_or_else(|_| root.clone()))
                    })
                }),
            None => None,
        };
        let source = if let Some(first) = sources.first() {
            let mut compatible = true;
            for other in &sources[1..] {
                if !first.compatible_source(other, &repo).await.unwrap_or(false) {
                    compatible = false;
                    break;
                }
                if let Some(parent) = &parent
                    && !first
                        .compatible_source(other, parent)
                        .await
                        .unwrap_or(false)
                {
                    compatible = false;
                    break;
                }
            }
            if compatible {
                first.clone()
            } else {
                runtime.version_work(AuthorSource::UnresolvedMixed)
            }
        } else {
            runtime.version_work(AuthorSource::GitConfig)
        };
        let execute = source.scope(async {
            if work == Work::Integrate {
                flow::sync_observed(runtime, &self.host_handle(), &repo).await
            } else {
                flow::sync(runtime, &self.host_handle(), &repo, true).await
            }
        });
        let result = match boundary {
            Some(project) => {
                svode_core::git::version_context::scope_project(project, execute).await
            }
            None => execute.await,
        };
        if result
            .as_ref()
            .map_or(true, |report| report.retry_same_context())
        {
            // Keep the admitted source on a network/auth/turn retry, not a
            // guessed current participant. The continuations hold no old claim.
            self.retain_sync_sources(&repo, &[source]);
        }
        if let Err(error) = &result {
            warn_sync_failed("background", error);
        }
        let after = match &cli {
            Some(cli) => rhythm::incoming_revision(cli, &repo, work).await,
            None => None,
        };
        let outcome = rhythm::outcome(&result, before.as_deref(), after.as_deref());
        self.plan_sync(|schedule| {
            let step = schedule.rhythm.finished(&repo, outcome, Instant::now());
            if schedule.is_retired(&repo) {
                schedule.rhythm.retire(&repo);
            }
            self.apply_sync(schedule, &repo, step);
        });
    }

    pub(super) fn record_synced(&self, repository: &Path) -> Option<u64> {
        match svode_core::git::last_sync::record(
            &self.state.last_sync_store,
            repository,
            SystemTime::now(),
        ) {
            Ok(at) => Some(at),
            Err(error) => {
                tracing::warn!("failed to record the last sync time: {error}");
                None
            }
        }
    }

    pub fn last_synced(&self, repository: &Path) -> Option<u64> {
        svode_core::git::last_sync::read(&self.state.last_sync_store, repository)
    }
}

/// Logs a failed sync with repository and typed refusal evidence.
pub fn warn_sync_failed(what: &str, error: &GitError) {
    match error {
        GitError::PublicationBlocked { repository, reason } => tracing::warn!(
            kind = error.kind(),
            repository = repository.as_str(),
            reason = %serde_json::to_string(reason).unwrap_or_default(),
            "{what} sync failed"
        ),
        _ => tracing::warn!(kind = error.kind(), "{what} sync failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_core::git::rhythm::Outcome;

    #[tokio::test]
    async fn an_idle_timer_survives_the_first_observer_leaving() {
        let config = tempfile::tempdir().unwrap();
        let (service, _) = super::super::tests::service(config.path());
        let repo = config.path().join("project");
        let now = Instant::now();
        service.plan_sync(|schedule| {
            for client in ["first", "second"] {
                schedule
                    .clients
                    .entry(client.into())
                    .or_default()
                    .insert(repo.clone());
                let step = schedule.rhythm.trigger(&repo, Trigger::Opened, true, now);
                if client == "first" {
                    assert_eq!(step, Step::Run(Work::Sync));
                } else {
                    assert_eq!(step, Step::Nothing);
                }
            }
            let step = schedule
                .rhythm
                .finished(&repo, Outcome::Checked { incoming: false }, now);
            assert!(matches!(step, Step::Arm(_)));
            service.apply_sync(schedule, &repo, step);
            assert_eq!(schedule.timers.len(), 1);
        });

        service.release_client("first");
        service.plan_sync(|schedule| {
            assert_eq!(schedule.observers(&repo), ["second"]);
            assert_eq!(schedule.timers.len(), 1);
        });
        service.release_client("second");
        service.plan_sync(|schedule| {
            assert!(schedule.observers(&repo).is_empty());
            assert!(schedule.timers.is_empty());
        });
    }
    #[tokio::test]
    async fn close_cancels_a_pending_commit_and_new_work_can_publish_without_an_observer() {
        use svode_core::git::policy::{GitUserPolicy, write_user_policy};

        let config = tempfile::tempdir().unwrap();
        let repo = config.path().canonicalize().unwrap().join("project");
        super::super::tests::project(&repo);
        write_user_policy(
            &repo,
            &GitUserPolicy {
                auto_sync: true,
                ..GitUserPolicy::default()
            },
        )
        .unwrap();
        let (service, _) = super::super::tests::service(config.path());
        let queued_client = service.sync_revision();
        let finishing_background_job = service.with_publication_revision(queued_client);

        service.committed(&repo);
        assert!(service.plan_sync(|schedule| schedule.timers.contains_key(&repo)));
        service.retire_sync_timer(&repo);
        finishing_background_job.committed(&repo);
        assert_eq!(
            service.plan_trigger(None, &repo, Trigger::Committed, queued_client),
            Step::Nothing
        );
        assert!(service.plan_sync(|schedule| schedule.timers.is_empty()));

        service.committed(&repo);
        assert!(service.plan_sync(
            |schedule| schedule.timers.contains_key(&repo) && schedule.clients.is_empty()
        ));
        // Another pre-close request cannot enter the resumed service either.
        assert_eq!(
            service.plan_trigger(None, &repo, Trigger::Opened, queued_client),
            Step::Nothing
        );
        service.close_on_quit().await;
    }
}
