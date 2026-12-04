use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};

use svode_agents::turns::{TurnBoundary, TurnFuture, TurnHold, TurnMark, TurnObserver};
use svode_core::git::host::GitHost;
use svode_core::git::versions::auto::AutoVersions;
use svode_core::git::versions::turns::{self, TurnBegin, TurnEnd, TurnWrap};
use svode_core::git::{
    GitError,
    version_context::{AuthorSource, VERSION_AUTHORITY_ACTIVE, VersionWork},
};

use tokio::task::JoinHandle;

use super::GitService;
use super::versions::repository_of;

#[derive(Default)]
pub(super) struct TurnJobs {
    terminal_reports: HashMap<String, TerminalReports>,
    active: Vec<JoinHandle<()>>,
}

struct TerminalReports {
    queue: VecDeque<Option<PathBuf>>,
    hold: Option<TurnHold>,
}

fn acp_key(turn: &TurnBoundary) -> String {
    format!("acp:{}:{}", turn.session.agent, turn.turn_id)
}

fn wrap_of(mark: Option<TurnMark>) -> TurnWrap {
    match mark {
        Some(TurnMark::AgentCommits) => TurnWrap::AgentCommits,
        None => TurnWrap::Version,
    }
}

impl TurnObserver for GitService {
    fn began(&self, turn: &TurnBoundary, work: Option<VersionWork>) -> TurnFuture {
        let service = self.clone();
        let key = acp_key(turn);
        let cwd = turn.cwd.clone();
        let wrap = wrap_of(turn.mark);
        Box::pin(async move {
            service
                .begin_bound_turn(&cwd, &key, wrap, work, false)
                .await
        })
    }

    fn ended(&self, turn: &TurnBoundary) {
        self.ended_holding(turn, None);
    }

    fn ended_holding(&self, turn: &TurnBoundary, hold: Option<TurnHold>) {
        self.end_turn_later_holding(acp_key(turn), hold);
    }
}

impl GitService {
    /// Reserve the accepted work before any prompt is promoted or dispatched.
    pub async fn prepare_turn(&self, cwd: &Path, mark: Option<TurnMark>) -> Result<(), GitError> {
        if let (Some(repo), Some(work)) = (repository_of(cwd), VersionWork::current()) {
            if let Some(closed) = turns::prepare(
                &self.state.runtime,
                self,
                &repo,
                &work,
                wrap_of(mark),
                self.state.effects.message_language(),
            )
            .await?
            {
                self.settle_version(repo, closed);
            }
        }
        Ok(())
    }

    pub fn local_turn_work(&self) -> Option<VersionWork> {
        VERSION_AUTHORITY_ACTIVE.then(|| self.state.runtime.version_work(AuthorSource::GitConfig))
    }

    pub async fn begin_turn(&self, cwd: &Path, key: &str, wrap: TurnWrap) {
        self.begin_bound_turn(cwd, key, wrap, VersionWork::current(), false)
            .await;
    }

    async fn begin_bound_turn(
        &self,
        cwd: &Path,
        key: &str,
        wrap: TurnWrap,
        work: Option<VersionWork>,
        late: bool,
    ) {
        let Some(repo) = repository_of(cwd) else {
            return;
        };
        let late = late || work.is_none();
        let work = work.or_else(|| self.local_turn_work());
        let result = turns::begin_bound(
            &self.state.runtime,
            self,
            &repo,
            key,
            wrap,
            self.state.effects.message_language(),
            work,
            late,
        )
        .await;
        match result {
            TurnBegin::First {
                closed: Some(closed),
            } => self.settle_version(repo, closed),
            TurnBegin::Mixed => self.settle_version(repo, Err(GitError::VersionAuthorConflict)),
            _ => {}
        }
    }

    async fn end_turn(&self, key: &str, held_project: bool) {
        let TurnEnd::Ended {
            repository,
            version,
            deferred,
        } = turns::end(
            &self.state.runtime,
            self,
            key,
            self.state.effects.message_language(),
        )
        .await
        else {
            return;
        };
        let commits = *version.as_ref().unwrap_or(&0);
        self.settle_version(
            repository.clone(),
            version.map(|commits| AutoVersions::Done {
                commits,
                next: None,
            }),
        );
        if held_project
            && self
                .state
                .effects
                .project_runtime()
                .hold_repository(&repository)
                .is_none()
        {
            self.retire_repositories([repository]);
            return;
        }
        let synced =
            commits > 0 && svode_core::git::policy::effective_user_policy(&repository).auto_sync;
        if deferred && !synced {
            self.schedule_auto_sync(&repository);
        }
        self.files_touched(&repository);
    }

    fn plan_turns<T>(&self, plan: impl FnOnce(&mut TurnJobs) -> T) -> T {
        plan(
            &mut self
                .state
                .turns
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    fn start_turn_job(&self, jobs: &mut TurnJobs, job: impl Future<Output = ()> + Send + 'static) {
        jobs.active.retain(|job| !job.is_finished());
        jobs.active.push(self.state.executor.spawn(job));
    }

    pub(super) async fn await_turn_jobs(&self) {
        let jobs = self.plan_turns(|jobs| std::mem::take(&mut jobs.active));
        for job in jobs {
            if let Err(error) = job.await {
                tracing::warn!("repository turn job failed: {error}");
            }
        }
    }

    /// Retain the caller's project claim until the final Git work completes.
    pub fn end_turn_later_holding(&self, key: String, hold: Option<TurnHold>) {
        let service = self.clone();
        self.plan_turns(|jobs| {
            self.start_turn_job(jobs, async move {
                let held_project = hold.is_some();
                let _hold = hold;
                service.end_turn(&key, held_project).await;
            });
        });
    }

    /// A terminal reports its live turn's directory, or the end of its turn.
    /// Process reports in order for one PTY even when several observers send
    /// status while the first Git operation is still running.
    pub fn observe_terminal(&self, pty_id: &str, running_cwd: Option<PathBuf>) {
        self.observe_terminal_holding(pty_id, running_cwd, None);
    }

    pub fn observe_terminal_holding(
        &self,
        pty_id: &str,
        running_cwd: Option<PathBuf>,
        hold: Option<TurnHold>,
    ) {
        let key = format!("terminal:{pty_id}");
        self.plan_turns(|jobs| {
            if let Some(pending) = jobs.terminal_reports.get_mut(&key) {
                if pending.queue.back() != Some(&running_cwd) {
                    pending.queue.push_back(running_cwd);
                }
                if hold.is_some() {
                    pending.hold = hold;
                }
                return;
            }
            jobs.terminal_reports.insert(
                key.clone(),
                TerminalReports {
                    queue: VecDeque::from([running_cwd]),
                    hold,
                },
            );
            let service = self.clone();
            self.start_turn_job(
                jobs,
                async move { service.process_terminal_reports(key).await },
            );
        });
    }

    async fn process_terminal_reports(&self, key: String) {
        loop {
            let report = self.plan_turns(|jobs| {
                let reports = jobs.terminal_reports.get_mut(&key)?;
                if let Some(report) = reports.queue.pop_front() {
                    return Some((report, reports.hold.is_some()));
                }
                jobs.terminal_reports.remove(&key);
                None
            });
            let Some((report, held_project)) = report else {
                return;
            };
            match report {
                Some(cwd) if !turns::running().contains(&key) => {
                    self.begin_bound_turn(
                        &cwd,
                        &key,
                        TurnWrap::Version,
                        self.local_turn_work(),
                        true,
                    )
                    .await;
                }
                None => self.end_turn(&key, held_project).await,
                Some(_) => {}
            }
        }
    }
}
