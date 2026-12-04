use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use svode_core::git::GitError;
use svode_core::git::autocommit::AutocommitService;
use svode_core::git::versions::auto::{self, AutoVersions, Closing};
use tokio::task::AbortHandle;

use super::{GitService, GitSignal};
use crate::error::AppError;

/// A content group closes after this long without changes; with the timer
/// slack, a version comes well within the 2 minutes 1.E allows.
pub(crate) const PAUSE: Duration = Duration::from_secs(60);
/// A group that closes right after its operation waits this long, so the
/// operation's own writes land first.
const OPERATION_DELAY: Duration = Duration::from_secs(1);
/// Leaving a Page waits for the editor to write its last change.
const LEAVE_DELAY: Duration = Duration::from_secs(2);
const SLACK: Duration = Duration::from_secs(1);

/// When each repository closes its groups next. Pure planning: the state
/// owns the timers that follow from it.
#[derive(Default)]
pub(super) struct Planner {
    repositories: HashMap<PathBuf, Schedule>,
}

#[derive(Default)]
struct Schedule {
    wake: Option<Instant>,
    generation: u64,
    left: Vec<String>,
    stopped: bool,
    suspended: bool,
    held_by_runtime: bool,
    timer: Option<AbortHandle>,
}

/// A timer to start: when, and the generation that keeps it current.
pub(crate) type Wake = (Instant, u64);

impl Planner {
    fn arm(&mut self, repo: &Path, at: Instant) -> Option<Wake> {
        let schedule = self.repositories.entry(repo.to_path_buf()).or_default();
        if schedule.wake.is_some_and(|wake| wake <= at) {
            return None;
        }
        if let Some(timer) = schedule.timer.take() {
            timer.abort();
        }
        schedule.wake = Some(at);
        schedule.generation += 1;
        Some((at, schedule.generation))
    }

    /// Content of the repository changed: its groups are checked after the
    /// pause unless a check is already planned.
    pub(crate) fn touched(&mut self, repo: &Path, now: Instant) -> Option<Wake> {
        if self
            .repositories
            .get(repo)
            .is_some_and(|schedule| schedule.wake.is_some())
        {
            return None;
        }
        self.repositories
            .entry(repo.to_path_buf())
            .or_default()
            .suspended = false;
        self.arm(repo, now + PAUSE)
    }

    /// A managed operation registered its changes: they close at once.
    pub(crate) fn operation(&mut self, repo: &Path, now: Instant) -> Option<Wake> {
        self.repositories
            .entry(repo.to_path_buf())
            .or_default()
            .suspended = false;
        self.arm(repo, now + OPERATION_DELAY)
    }

    /// The user left a Page or Collection at `path` of the repository.
    pub(crate) fn left(&mut self, repo: &Path, path: String, now: Instant) -> Option<Wake> {
        let schedule = self.repositories.entry(repo.to_path_buf()).or_default();
        schedule.suspended = false;
        if !schedule.left.contains(&path) {
            schedule.left.push(path);
        }
        self.arm(repo, now + LEAVE_DELAY)
    }

    /// The timer of `generation` fired: the paths left since the last check,
    /// or `None` when a newer timer replaced it.
    pub(crate) fn take(&mut self, repo: &Path, generation: u64) -> Option<Vec<String>> {
        let schedule = self.repositories.get_mut(repo)?;
        if schedule.generation != generation || schedule.wake.is_none() {
            return None;
        }
        schedule.wake = None;
        schedule.timer.take();
        Some(std::mem::take(&mut schedule.left))
    }

    /// A check ended. Only open groups plan the next one: a refused commit
    /// and a repository in a waiting state wait for the next closing.
    pub(crate) fn finished(
        &mut self,
        repo: &Path,
        next: Option<Duration>,
        now: Instant,
    ) -> Option<Wake> {
        if self
            .repositories
            .get(repo)
            .is_some_and(|schedule| schedule.suspended)
        {
            return None;
        }
        next.and_then(|next| self.arm(repo, now + next + SLACK))
    }

    /// Record whether the repository shows the commit stop now; `true` when
    /// that changed.
    pub(crate) fn set_stopped(&mut self, repo: &Path, stopped: bool) -> bool {
        let schedule = self.repositories.entry(repo.to_path_buf()).or_default();
        std::mem::replace(&mut schedule.stopped, stopped) != stopped
    }

    fn suspend(&mut self, repo: &Path) {
        if let Some(schedule) = self.repositories.get_mut(repo) {
            if let Some(timer) = schedule.timer.take() {
                timer.abort();
            }
            schedule.wake = None;
            schedule.suspended = true;
        }
    }

    pub(crate) fn repositories(&self) -> Vec<PathBuf> {
        self.repositories.keys().cloned().collect()
    }
}

pub(crate) fn repository_of(space: &Path) -> Option<PathBuf> {
    auto::repository_of(space).map(|repo| std::fs::canonicalize(&repo).unwrap_or(repo))
}

fn enabled_repository(space: &Path) -> Option<PathBuf> {
    repository_of(space).filter(|repo| auto::lifecycle(repo).is_some())
}

impl GitService {
    #[cfg(test)]
    pub(super) fn has_version_timer(&self, repo: &Path) -> bool {
        self.plan_version(|planner| {
            planner
                .repositories
                .get(repo)
                .is_some_and(|schedule| schedule.timer.is_some())
        })
    }

    #[cfg(test)]
    pub(super) fn next_version_wait(&self, repo: &Path) -> Option<Duration> {
        self.plan_version(|planner| {
            planner
                .repositories
                .get(repo)?
                .wake
                .map(|at| at.saturating_duration_since(Instant::now()))
        })
    }

    fn plan_version<T>(&self, plan: impl FnOnce(&mut Planner) -> T) -> T {
        plan(
            &mut self
                .state
                .versions
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    /// A file changed on disk.
    pub fn files_touched(&self, space: &Path) {
        if let Some(repo) = enabled_repository(space) {
            let wake = self.plan_version(|planner| planner.touched(&repo, Instant::now()));
            self.start_version_timer(repo, wake);
        }
    }

    pub(super) fn content_operation(&self, space: &Path) {
        if let Some(repo) = enabled_repository(space) {
            let wake = self.plan_version(|planner| planner.operation(&repo, Instant::now()));
            self.start_version_timer(repo, wake);
        }
    }

    pub fn leave_page(&self, space: &Path, path: &str) -> Result<(), AppError> {
        let Some(root) = auto::repository_of(space).filter(|repo| auto::lifecycle(repo).is_some())
        else {
            return Ok(());
        };
        let relative = svode_core::git::path::repo_relative_from_base(
            &root,
            &space.join(path),
            svode_core::git::path::RootMode::Reject,
        )?;
        let repo = std::fs::canonicalize(&root).unwrap_or(root);
        let wake = self.plan_version(|planner| planner.left(&repo, relative, Instant::now()));
        self.start_version_timer(repo, wake);
        Ok(())
    }

    /// Leaving a focused client or starting a sync closes every open group.
    pub async fn close_versions(&self, spaces: &[PathBuf]) {
        let mut seen = HashSet::new();
        for repo in spaces.iter().filter_map(|space| enabled_repository(space)) {
            if seen.insert(repo.clone()) {
                self.run_version(repo, Closing::all(PAUSE)).await;
            }
        }
    }

    pub(super) fn retire_version_timer(&self, repo: &Path) {
        self.plan_version(|planner| planner.suspend(repo));
    }

    /// Stop timers and return the repositories still eligible for exit flush.
    /// Retired projects may already belong to another runtime.
    pub(super) fn cancel_version_timers(&self) -> Vec<PathBuf> {
        self.plan_version(|planner| {
            let repositories = planner.repositories();
            let flush = repositories
                .iter()
                .filter(|repo| {
                    let schedule = &planner.repositories[*repo];
                    !schedule.held_by_runtime || !schedule.suspended
                })
                .cloned()
                .collect();
            for repo in repositories {
                planner.suspend(&repo);
            }
            flush
        })
    }

    fn start_version_timer(&self, repo: PathBuf, wake: Option<Wake>) {
        let Some((at, generation)) = wake else { return };
        let service = self.with_publication_revision(self.sync_revision());
        let task_repo = repo.clone();
        self.plan_version(|planner| {
            let Some(schedule) = planner.repositories.get_mut(&repo) else {
                return;
            };
            if schedule.generation != generation || schedule.wake.is_none() || self.closing() {
                return;
            }
            let hold = self.state.effects.project_runtime().hold_repository(&repo);
            schedule.held_by_runtime |= hold.is_some();
            let timer = self.state.executor.spawn(async move {
                let _hold = hold;
                tokio::time::sleep_until(at.into()).await;
                let left = service.plan_version(|planner| planner.take(&task_repo, generation));
                if let Some(left) = left {
                    service.run_version(task_repo, timer_closing(left)).await;
                }
            });
            schedule.timer = Some(timer.abort_handle());
        });
    }

    async fn run_version(&self, repo: PathBuf, closing: Closing) {
        let boundary = self.state.effects.background_project_boundary(&repo);
        let Ok(_work) = self
            .state
            .effects
            .admit_background_work(&repo, "automatic_version")
        else {
            return;
        };
        let close = Box::pin(auto::close(
            &self.state.runtime,
            self,
            &repo,
            &closing,
            self.state.effects.message_language(),
        ));
        let result = match boundary {
            Some(project) => svode_core::git::version_context::scope_project(project, close).await,
            None => close.await,
        };
        self.settle_version(repo, result);
    }

    pub(super) fn settle_version(&self, repo: PathBuf, result: Result<AutoVersions, GitError>) {
        let (next, error) = match result {
            Ok(AutoVersions::Done { next, .. }) => (next, None),
            Ok(AutoVersions::Off | AutoVersions::Held(_)) => return,
            Err(error) => {
                tracing::warn!(kind = error.kind(), "automatic version refused");
                let error = serde_json::to_value(AppError::from(error))
                    .unwrap_or_else(|_| serde_json::json!({ "kind": "general" }));
                (None, Some(error))
            }
        };
        let (changed, wake) = self.plan_version(|planner| {
            (
                planner.set_stopped(&repo, error.is_some()),
                planner.finished(&repo, next, Instant::now()),
            )
        });
        if changed || error.is_some() {
            self.publish_repository_signal(&repo, |project_path| GitSignal::AutoVersion {
                project_path,
                repository: repo.to_string_lossy().into_owned(),
                error: error.clone(),
            });
        }
        self.start_version_timer(repo, wake);
    }

    pub async fn commit_space_creations(&self, autocommit: &AutocommitService, project: &Path) {
        let Ok(_work) = self
            .state
            .effects
            .admit_background_work(project, "space_creation_version")
        else {
            return;
        };
        match autocommit.commit_space_creations(project).await {
            Ok(_) => {}
            Err(GitError::SourceBusy { .. }) => {
                tracing::info!("creation commit deferred while another writer holds the project");
            }
            Err(error) => {
                tracing::warn!(kind = error.kind(), "creation commit refused");
                self.settle_version(project.to_path_buf(), Err(error));
            }
        }
    }
}

fn timer_closing(left: Vec<String>) -> Closing {
    Closing {
        left,
        ..Closing::paused(PAUSE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> PathBuf {
        PathBuf::from("/project")
    }

    #[test]
    fn a_change_plans_one_check_after_the_pause_and_later_changes_keep_it() {
        let mut planner = Planner::default();
        let now = Instant::now();
        let (at, generation) = planner.touched(&repo(), now).expect("timer");
        assert_eq!(at, now + PAUSE);
        assert_eq!(planner.touched(&repo(), now + Duration::from_secs(5)), None);
        assert_eq!(planner.take(&repo(), generation), Some(Vec::new()));
        // An open group plans the check at its pause; a version comes
        // within 2 minutes of its last change.
        let (at, _) = planner
            .finished(&repo(), Some(Duration::from_secs(40)), now)
            .expect("next check");
        assert!(at - now <= Duration::from_secs(41));
        assert!(PAUSE + SLACK + LEAVE_DELAY < Duration::from_secs(120));
    }

    #[test]
    fn leaving_a_page_and_an_operation_bring_the_check_forward() {
        let mut planner = Planner::default();
        let now = Instant::now();
        let (_, first) = planner.touched(&repo(), now).unwrap();
        let (at, second) = planner.left(&repo(), "a.md".into(), now).unwrap();
        assert_eq!(at, now + LEAVE_DELAY);
        // The replaced timer does nothing when it fires.
        assert_eq!(planner.take(&repo(), first), None);
        let (at, third) = planner.operation(&repo(), now).unwrap();
        assert_eq!(at, now + OPERATION_DELAY);
        assert_eq!(planner.take(&repo(), second), None);
        assert_eq!(planner.take(&repo(), third), Some(vec!["a.md".to_string()]));
    }

    #[test]
    fn a_refused_commit_is_tried_once_at_the_next_closing_not_in_a_loop() {
        let mut planner = Planner::default();
        let now = Instant::now();
        let (_, generation) = planner.touched(&repo(), now).unwrap();
        planner.take(&repo(), generation).unwrap();
        // The check failed: no timer follows from it.
        assert!(planner.set_stopped(&repo(), true));
        assert_eq!(planner.finished(&repo(), None, now), None);
        assert!(!planner.set_stopped(&repo(), true));
        // The next change of a group plans exactly one attempt.
        let (_, generation) = planner.touched(&repo(), now).expect("next closing");
        assert_eq!(planner.touched(&repo(), now), None);
        planner.take(&repo(), generation).unwrap();
        assert!(planner.set_stopped(&repo(), false));
    }
}
