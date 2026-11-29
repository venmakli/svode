use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};

use svode_agents::turns::{TurnBoundary, TurnFuture, TurnMark, TurnObserver};
use svode_core::git::host::GitHost;
use svode_core::git::versions::auto::AutoVersions;
use svode_core::git::versions::turns::{self, TurnBegin, TurnEnd, TurnWrap};

use tokio::task::JoinHandle;

use super::GitService;
use super::versions::repository_of;

#[derive(Default)]
pub(super) struct TurnJobs {
    terminal_reports: HashMap<String, VecDeque<Option<PathBuf>>>,
    active: Vec<JoinHandle<()>>,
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
    fn began(&self, turn: &TurnBoundary) -> TurnFuture {
        let service = self.clone();
        let key = acp_key(turn);
        let cwd = turn.cwd.clone();
        let wrap = wrap_of(turn.mark);
        Box::pin(async move { service.begin_turn(&cwd, &key, wrap).await })
    }

    fn ended(&self, turn: &TurnBoundary) {
        self.end_turn_later(acp_key(turn));
    }
}

impl GitService {
    pub async fn begin_turn(&self, cwd: &Path, key: &str, wrap: TurnWrap) {
        let Some(repo) = repository_of(cwd) else {
            return;
        };
        let result = turns::begin(
            &self.state.runtime,
            self,
            &repo,
            key,
            wrap,
            self.state.effects.message_language(),
        )
        .await;
        if let TurnBegin::First {
            closed: Some(closed),
        } = result
        {
            self.settle_version(repo, closed);
        }
    }

    pub async fn end_turn(&self, key: &str) {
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

    pub fn end_turn_later(&self, key: String) {
        let service = self.clone();
        self.plan_turns(|jobs| {
            self.start_turn_job(jobs, async move { service.end_turn(&key).await });
        });
    }

    /// A terminal reports its live turn's directory, or the end of its turn.
    /// Process reports in order for one PTY even when several observers send
    /// status while the first Git operation is still running.
    pub fn observe_terminal(&self, pty_id: &str, running_cwd: Option<PathBuf>) {
        let key = format!("terminal:{pty_id}");
        self.plan_turns(|jobs| {
            if let Some(pending) = jobs.terminal_reports.get_mut(&key) {
                if pending.back() != Some(&running_cwd) {
                    pending.push_back(running_cwd);
                }
                return;
            }
            jobs.terminal_reports
                .insert(key.clone(), VecDeque::from([running_cwd]));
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
                let next = jobs
                    .terminal_reports
                    .get_mut(&key)
                    .and_then(VecDeque::pop_front);
                if next.is_none() {
                    jobs.terminal_reports.remove(&key);
                }
                next
            });
            let Some(report) = report else { return };
            match report {
                Some(cwd) if !turns::running().contains(&key) => {
                    self.begin_turn(&cwd, &key, TurnWrap::Version).await;
                }
                None => self.end_turn(&key).await,
                Some(_) => {}
            }
        }
    }
}
