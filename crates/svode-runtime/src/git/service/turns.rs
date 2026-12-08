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
    explicit_terminal_started: HashMap<String, ExplicitTerminalStart>,
    active: Vec<JoinHandle<()>>,
}

/// Catalogue timestamps have whole-second precision. An old equal-second
/// idle row cannot prove that the newly delivered command completed.
struct ExplicitTerminalStart {
    after: i64,
    delivered: bool,
}

impl ExplicitTerminalStart {
    fn holds(&self, session: &crate::agent_sessions::catalog::AgentSession) -> bool {
        use svode_agents::status::SessionState;
        if !session.runtime.as_ref().is_some_and(|rt| rt.live) {
            return false;
        }
        !self.delivered
            || !matches!(session.status.state, SessionState::Idle { .. })
            || activity_seconds(&session.last_activity_at)
                .is_none_or(|activity| activity <= self.after)
    }
}

fn activity_seconds(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp())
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

    /// Prepare and begin the single repository Version group used by a
    /// Routine. The caller scopes dispatch with the returned Work and closes
    /// this same key on the existing ordinary outcome (or non-start).
    pub async fn routine_began(
        &self,
        repository: &Path,
    ) -> Result<(String, Option<VersionWork>), GitError> {
        let key = format!(
            "routine:{}",
            ulid::Ulid::new().to_string().to_ascii_lowercase()
        );
        let work = VersionWork::current().or_else(|| self.local_turn_work());
        let begin = async {
            self.prepare_turn(repository, None).await?;
            self.begin_turn(repository, &key, TurnWrap::Version).await;
            Ok::<_, GitError>(())
        };
        match &work {
            Some(work) => work.scope(begin).await?,
            None => begin.await?,
        }
        Ok((key, work))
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

    /// The caller prepared the original Work before opening this shell. Bind
    /// it before issuing the first CLI command; a known incompatible turn
    /// must never enter the provider. Later unstructured input is observed
    /// through the existing late-native path, not the last attached device.
    pub async fn begin_terminal_resume(
        &self,
        cwd: &Path,
        pty_id: &str,
        baseline_activity: &str,
    ) -> Result<(), GitError> {
        let Some(repo) = repository_of(cwd) else {
            return Ok(());
        };
        let work = VersionWork::current();
        if VERSION_AUTHORITY_ACTIVE && work.is_none() {
            return Err(GitError::VersionAuthorConflict);
        }
        let key = format!("terminal:{pty_id}");
        let after = activity_seconds(baseline_activity)
            .unwrap_or(i64::MIN)
            .max(chrono::Utc::now().timestamp());
        self.plan_turns(|jobs| {
            jobs.explicit_terminal_started.insert(
                key.clone(),
                ExplicitTerminalStart {
                    after,
                    delivered: false,
                },
            );
        });
        let result = turns::begin_bound(
            &self.state.runtime,
            self,
            &repo,
            &key,
            TurnWrap::Version,
            self.state.effects.message_language(),
            work,
            false,
        )
        .await;
        match result {
            TurnBegin::First {
                closed: Some(closed),
            } => self.settle_version(repo, closed),
            TurnBegin::Mixed => {
                self.settle_version(repo, Err(GitError::VersionAuthorConflict));
                self.observe_terminal_holding(pty_id, None, None);
                return Err(GitError::VersionAuthorConflict);
            }
            _ => {}
        }
        Ok(())
    }

    pub fn terminal_resume_command_delivered(&self, pty_id: &str) {
        let key = format!("terminal:{pty_id}");
        self.plan_turns(|jobs| {
            if let Some(start) = jobs.explicit_terminal_started.get_mut(&key) {
                start.delivered = true;
            }
        });
    }

    /// Both placements observe their own catalogue. Only the current physical
    /// PTY/session binding can report a turn (a stale row after re-bind cannot
    /// close a different session). Historic/unknown idle cannot end an
    /// admitted resume, including before its command reaches the shell.
    pub fn observe_terminal_sessions(
        &self,
        terminals: &crate::terminal::TerminalManager,
        sessions: &[crate::agent_sessions::catalog::AgentSession],
    ) {
        for session in sessions {
            let Some((pty_id, running_dir)) = terminal_turn(session) else {
                continue;
            };
            if !terminals.owns_session_surface(pty_id, session) {
                continue;
            }
            let key = format!("terminal:{pty_id}");
            let skip = self.plan_turns(|jobs| {
                let Some(started) = jobs.explicit_terminal_started.get(&key) else {
                    return false;
                };
                if started.holds(session) {
                    return true;
                }
                jobs.explicit_terminal_started.remove(&key);
                false
            });
            if !skip {
                self.observe_terminal(pty_id, running_dir);
            }
        }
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
            if running_cwd.is_none() {
                jobs.explicit_terminal_started.remove(&key);
            }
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

fn terminal_turn(
    session: &crate::agent_sessions::catalog::AgentSession,
) -> Option<(&str, Option<PathBuf>)> {
    let runtime = session.runtime.as_ref()?;
    if runtime.acp_session.is_some() {
        return None;
    }
    let pty_id = runtime.pty_id.as_deref()?;
    let cwd = session
        .cwd
        .as_deref()
        .or(session.space_path.as_deref())
        .map(PathBuf::from);
    Some((
        pty_id,
        cwd.filter(|_| runtime.live && session.status.state.in_turn()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_sessions::catalog::{AgentSession, AgentSessionRuntime};
    use svode_agents::status::{SessionState, SessionStatus, StatusConfidence, StatusSource};

    fn session(status: SessionStatus, runtime: Option<AgentSessionRuntime>) -> AgentSession {
        let mut session: AgentSession = serde_json::from_value(serde_json::json!({
            "id": "claude:native:s1",
            "source": "claude-code",
            "sourceSessionId": "s1",
            "title": "Work",
            "titleSource": "cli-title",
            "status": { "state": "unknown", "source": "none", "confidence": "approximate" },
            "scopeKind": "space",
            "scopeStatus": "ready",
            "scopeConfidence": "exact",
            "cwd": "/project/Space",
            "lastActivityAt": "2026-10-31T00:00:00Z",
            "capabilities": { "canResume": false }
        }))
        .expect("session");
        session.status = status;
        session.runtime = runtime;
        session
    }

    fn pty(live: bool) -> Option<AgentSessionRuntime> {
        Some(AgentSessionRuntime {
            pty_id: Some("p1".into()),
            pid: None,
            live,
            last_output_at: None,
            last_input_at: None,
            acp_session: None,
            approximate_binding: false,
        })
    }

    fn known(state: SessionState) -> SessionStatus {
        SessionStatus {
            state,
            source: StatusSource::NativeStatusReader,
            confidence: StatusConfidence::Approximate,
        }
    }

    #[test]
    fn historical_same_second_idle_cannot_settle_admitted_resume() {
        let mut idle = session(known(SessionState::Idle { stop_reason: None }), pty(true));
        let mut start = ExplicitTerminalStart {
            after: activity_seconds(&idle.last_activity_at).unwrap(),
            delivered: false,
        };
        assert!(start.holds(&idle));
        start.delivered = true;
        assert!(start.holds(&idle));
        idle.last_activity_at = "2026-10-31T00:00:01Z".into();
        start.delivered = false;
        assert!(start.holds(&idle));
        start.delivered = true;
        assert!(!start.holds(&idle));
        idle.status = SessionStatus::unknown();
        assert!(start.holds(&idle));
        idle.runtime = pty(false);
        assert!(!start.holds(&idle));
    }

    #[test]
    fn a_terminal_session_marks_a_turn_only_with_a_known_running_status() {
        let running = session(known(SessionState::Running), pty(true));
        assert_eq!(
            terminal_turn(&running),
            Some(("p1", Some(PathBuf::from("/project/Space"))))
        );
        // A status Stage 10 does not know defers nothing.
        let unknown = session(SessionStatus::unknown(), pty(true));
        assert_eq!(terminal_turn(&unknown), Some(("p1", None)));
        // An idle session and a terminal whose process ended end the turn.
        let idle = session(known(SessionState::Idle { stop_reason: None }), pty(true));
        assert_eq!(terminal_turn(&idle), Some(("p1", None)));
        let exited = session(known(SessionState::Running), pty(false));
        assert_eq!(terminal_turn(&exited), Some(("p1", None)));
    }

    #[test]
    fn sessions_outside_a_terminal_or_driven_over_acp_are_not_terminal_turns() {
        assert_eq!(
            terminal_turn(&session(known(SessionState::Running), None)),
            None
        );
        let mut acp = pty(true);
        acp.as_mut().unwrap().acp_session = Some(svode_agents::identity::SessionKey::from_acp(
            "claude-code",
            "s1",
            false,
        ));
        assert_eq!(
            terminal_turn(&session(known(SessionState::Running), acp)),
            None
        );
    }
}
