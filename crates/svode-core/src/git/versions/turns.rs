//! Agent turns and Routine runs in a repository (Stage 11 1.E «Ходы
//! агентов», «Рутины»). With content commits on, the open groups of a
//! repository close before the first turn; while at least one turn runs,
//! the repository makes no versions and no integration step that changes
//! its working copy; after the last turn the content and system paths the
//! turns changed land as one version. Paths the Svode editor wrote meanwhile
//! and no turn touched keep their own groups. With only system commits on,
//! a turn only holds the system groups of the repository: they close by
//! their own rules after it (DF-322 R3).
//!
//! Turn boundaries are runtime state of this process: a host (Desktop)
//! binds the signals of the agent runtime, terminal status and Routine
//! runs by their host keys. Only unresolved authority evidence survives
//! a process restart; it carries no session, participant or author data and
//! is never written into a version.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use super::super::GitError;
use super::super::cli::GitCli;
use super::super::host::GitHost;
use super::super::ops;
use super::super::state::GitRuntime;
use super::super::version_context::VersionWork;
use super::MessageLanguage;
use super::auto::{self, AutoVersions, Closing, Lifecycle, Select};

/// Whether Svode wraps a turn in a version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnWrap {
    /// An ordinary turn or a Routine run: the groups close before it and
    /// its changes become the version of the turn.
    Version,
    /// A turn sent with the request «Зафиксировать с агентом» (or another
    /// request that leaves the commits to the agent): nothing is committed
    /// before it and no version of it is made; what the agent leaves
    /// uncommitted returns to the ordinary groups.
    AgentCommits,
}

/// What the start of a turn did.
#[derive(Debug)]
pub enum TurnBegin {
    /// Content and system commits are off, and there is no managed
    /// authority to retain for later explicit versioning.
    Off,
    /// The first turn of the repository: the groups before it closed with
    /// `closed` (`None` for a turn that leaves commits to the agent and with
    /// only system commits on). A refused commit does not stop the turn: its
    /// edits stay in the working copy and the refusal is the host's commit
    /// stop.
    First {
        closed: Option<Result<AutoVersions, GitError>>,
    },
    /// Another turn already runs in the repository; nothing closed.
    Joined,
    /// A late writer cannot be stopped, but its automatic version cannot
    /// be assigned to one verified author.
    Mixed,
}

/// What the end of a turn did.
#[derive(Debug)]
pub enum TurnEnd {
    /// No turn has this key.
    Unknown,
    /// Other turns still run in `repository`.
    Continuing { repository: PathBuf },
    /// The last turn of `repository` ended. `version` is the number of
    /// versions of the turn (0 or 1) or the refused commit, whose edits stay
    /// in the working copy; `deferred` says that a sync left its integration
    /// for after the turn.
    Ended {
        repository: PathBuf,
        version: Result<usize, GitError>,
        deferred: bool,
    },
}

/// A file as the turn bookkeeping sees it: its size and modification time,
/// `None` when it does not exist.
type Stamp = Option<(u64, SystemTime)>;

/// The turns of one repository from the start of the first until the end
/// of the last.
struct Period {
    /// Content commits were on when the period started: it holds the
    /// integration and may end in a version.
    content: bool,
    holds_groups: bool,
    work: Option<VersionWork>,
    mixed: bool,
    /// Running turns by host key, with whether each is wrapped in a version.
    active: HashMap<String, TurnWrap>,
    /// At least one turn of the period is wrapped in a version.
    wraps: bool,
    /// Repository-relative paths changed when the period started.
    baseline: HashMap<String, Stamp>,
    /// Paths the Svode editor wrote during the period, as it left them.
    editor: HashMap<String, Stamp>,
    /// A sync left its integration for after the period.
    deferred: bool,
}

impl Period {
    fn join(&mut self, key: &str, wrap: TurnWrap) {
        self.active.insert(key.to_owned(), wrap);
        self.wraps |= wrap == TurnWrap::Version;
    }

    /// Whether the turns of the period changed `path`: changed since the
    /// period started and not left as the editor wrote it.
    fn changed(&self, repo: &Path, path: &str) -> bool {
        let now = stamp(&repo.join(path));
        let since_start = self.baseline.get(path).is_none_or(|start| *start != now);
        let editor_only = self.editor.get(path).is_some_and(|wrote| *wrote == now);
        since_start && !editor_only
    }
}

/// The turns of this process by canonical repository root.
#[derive(Default)]
struct Turns {
    periods: Mutex<HashMap<PathBuf, Period>>,
    transitions: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    // A marker for a known completed work whose uncommitted groups are
    // still retained by this runtime. Its absence after restart means
    // the disk evidence is not sufficient to infer the former author.
    retained: Mutex<HashMap<PathBuf, BTreeSet<String>>>,
    // A mixed period stays stopped in memory even if the filesystem refuses
    // to persist the recovery marker.
    stopped: Mutex<BTreeSet<PathBuf>>,
    closing: Mutex<HashMap<PathBuf, bool>>,
}

tokio::task_local! {
    // The task closing this accepted period may write its retained version.
    // A concurrent writer must not mistake the closing guard for permission.
    static CLOSING_REPOSITORY: PathBuf;
}

fn turns() -> &'static Turns {
    static TURNS: OnceLock<Turns> = OnceLock::new();
    TURNS.get_or_init(Turns::default)
}

fn periods() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Period>> {
    turns()
        .periods
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn canonical(repo: &Path) -> PathBuf {
    std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf())
}

fn stamp(path: &Path) -> Stamp {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

/// Whether a turn runs in `repo` now: content versions and integration
/// steps that change its working copy wait.
pub fn holds(repo: &Path) -> bool {
    turns()
        .closing
        .lock()
        .unwrap()
        .contains_key(&canonical(repo))
        || periods()
            .get(&canonical(repo))
            .is_some_and(|period| period.holds_groups && !period.active.is_empty())
}

/// A sync reached its integration step while a turn runs in `repo` with
/// content commits on: the step does not run and the period remembers to
/// sync after it. `false` when no such turn runs.
pub(crate) fn defer_integration(repo: &Path) -> bool {
    if let Some(deferred) = turns().closing.lock().unwrap().get_mut(&canonical(repo)) {
        *deferred = true;
        return true;
    }
    match periods()
        .get_mut(&canonical(repo))
        .filter(|period| period.content && !period.active.is_empty())
    {
        Some(period) => {
            period.deferred = true;
            true
        }
        None => false,
    }
}

fn transition(repo: &Path) -> Arc<tokio::sync::Mutex<()>> {
    turns()
        .transitions
        .lock()
        .unwrap()
        .entry(canonical(repo))
        .or_default()
        .clone()
}

struct ClosingGuard(PathBuf);
impl ClosingGuard {
    fn new(repo: &Path) -> Self {
        let repo = canonical(repo);
        turns().closing.lock().unwrap().insert(repo.clone(), false);
        Self(repo)
    }

    fn deferred(&self) -> bool {
        turns()
            .closing
            .lock()
            .unwrap()
            .get(&self.0)
            .copied()
            .unwrap_or(false)
    }
}
impl Drop for ClosingGuard {
    fn drop(&mut self) {
        turns().closing.lock().unwrap().remove(&self.0);
    }
}

fn marker_path(repo: &Path) -> Result<PathBuf, GitError> {
    let dot = repo.join(".git");
    let dir = if dot.is_dir() {
        dot
    } else {
        let text = std::fs::read_to_string(&dot)?;
        let gitdir = text
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:"))
            .ok_or_else(|| GitError::GitCommandFailed("Cannot locate repository metadata".into()))?
            .trim();
        repo.join(gitdir)
    };
    Ok(dir.join("svode-version-author-period"))
}

fn mark(repo: &Path) -> Result<(), GitError> {
    let path = marker_path(repo)?;
    std::fs::write(&path, b"unclosed version authority\n")?;
    Ok(())
}

fn unmark(repo: &Path) -> Result<(), GitError> {
    let path = marker_path(repo)?;
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    turns().retained.lock().unwrap().remove(&canonical(repo));
    turns().stopped.lock().unwrap().remove(&canonical(repo));
    Ok(())
}

fn stop_mixed(repo: &Path) {
    turns().stopped.lock().unwrap().insert(canonical(repo));
    if let Err(error) = mark(repo) {
        tracing::warn!(
            kind = error.kind(),
            "could not persist mixed version evidence"
        );
    }
}

/// Runtime-only permit evidence is never reconstructed from FS notices.
/// A marker left after an interrupted/mixed period stops automatic versions
/// until a reviewed explicit save finishes (or Git is already clean).
pub(crate) async fn author_stop(cli: &GitCli, repo: &Path) -> Result<bool, GitError> {
    let repo = canonical(repo);
    if let Some(period) = periods().get(&repo) {
        return Ok(period.mixed);
    }
    if turns().retained.lock().unwrap().contains_key(&repo) {
        return Ok(false);
    }
    if !turns().stopped.lock().unwrap().contains(&repo) && !marker_path(&repo)?.exists() {
        return Ok(false);
    }
    if !ops::full_status(cli, &repo)
        .await?
        .files
        .iter()
        .any(|file| !super::super::policy::contains(&file.path))
    {
        unmark(&repo)?;
        return Ok(false);
    }
    Ok(true)
}

/// Explicit review is allowed only after the work ended, not while an
/// inseparable period is still writing. It never starts an agent again.
pub(crate) async fn commit_allowed(cli: &GitCli, repo: &Path) -> Result<(), GitError> {
    if turns()
        .closing
        .lock()
        .unwrap()
        .contains_key(&canonical(repo))
    {
        return Ok(());
    }
    if author_stop(cli, repo).await? {
        return Err(GitError::VersionAuthorConflict);
    }
    Ok(())
}

pub(crate) fn review_allowed(repo: &Path) -> Result<(), GitError> {
    if turns()
        .closing
        .lock()
        .unwrap()
        .contains_key(&canonical(repo))
        || periods()
            .get(&canonical(repo))
            .is_some_and(|period| period.mixed)
    {
        return Err(GitError::VersionAuthorConflict);
    }
    Ok(())
}

pub(crate) async fn settle_review(cli: &GitCli, repo: &Path) -> Result<(), GitError> {
    let repo = canonical(repo);
    if periods().contains_key(&repo) {
        return Ok(());
    }
    if !turns().stopped.lock().unwrap().contains(&repo) && !marker_path(&repo)?.exists() {
        return Ok(());
    }
    let status = ops::full_status(cli, &repo).await?;
    let retained = turns().retained.lock().unwrap().get(&repo).cloned();
    let clean = match retained {
        Some(paths) => !status.files.iter().any(|file| paths.contains(&file.path)),
        None => !status
            .files
            .iter()
            .any(|file| !super::super::policy::contains(&file.path)),
    };
    if clean {
        unmark(&repo)?;
    }
    Ok(())
}

/// The exact current accepted context for a verified managed launch only.
pub fn work_for_turn(key: &str) -> Option<VersionWork> {
    periods()
        .values()
        .find(|period| period.active.contains_key(key))
        .and_then(|period| period.work.clone())
}

/// Managed request admission happens before draft promotion, prompt or run
/// persistence. Close prior groups only before the first turn; a different
/// live period is never interrupted. The retained Work is the permit used
/// by the asynchronous observer.
pub async fn prepare(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    repo: &Path,
    work: &VersionWork,
    wrap: TurnWrap,
    language: MessageLanguage,
) -> Result<Option<Result<AutoVersions, GitError>>, GitError> {
    let repo = canonical(repo);
    let lock = transition(&repo);
    let _transition = lock.lock().await;
    let has_period = periods().contains_key(&repo);
    if periods().get(&repo).is_some_and(|period| period.mixed) {
        return Err(GitError::VersionAuthorConflict);
    }
    let cli = runtime.require_cli()?;
    if author_stop(&cli, &repo).await? {
        return Err(GitError::VersionAuthorConflict);
    }
    let closed = if !has_period && wrap == TurnWrap::Version && auto::enabled(&repo) {
        Some(
            Box::pin(auto::version(
                runtime,
                host,
                &repo,
                language,
                Lifecycle::Content,
                Select::Closing(&Closing::all(std::time::Duration::ZERO)),
            ))
            .await,
        )
    } else {
        None
    };
    // Unknown dirty work before a participant turn is not evidence of the
    // participant. If a normal close could not separate it, refuse a new
    // arbitrary-repository turn rather than annexing those changes.
    if !has_period && work.participant_source() {
        let dirty = ops::full_status(&cli, &repo).await?;
        let known = runtime.pending().peek_under(&repo);
        let unknown = dirty
            .files
            .iter()
            .filter(|file| !super::super::policy::contains(&file.path))
            .any(|file| {
                !known.iter().any(|registration| {
                    registration.work.is_some()
                        && registration.paths.iter().any(|path| {
                            super::super::version_context::physical_path(path)
                                .is_ok_and(|path| repo.join(&file.path).starts_with(path))
                        })
                })
            });
        if unknown {
            // This also preserves AgentCommits intent: no automatic
            // preclose is introduced for it.
            if !work.compatible_host(&repo).await.unwrap_or(false) {
                return Err(GitError::VersionAuthorConflict);
            }
        }
    }
    work.admit_turn(&repo).await?;
    Ok(closed)
}
/// The turn `key` of a session or a Routine run starts in `repo`. With
/// content commits on, the first turn wrapped in a version closes the open
/// groups of the repository first; a turn that leaves commits to the agent
/// closes nothing. With only system commits on, the turn holds the system
/// groups and closes nothing. Without either the turn is not tracked.
#[cfg(test)]
pub(crate) async fn begin(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    repo: &Path,
    key: &str,
    wrap: TurnWrap,
    language: MessageLanguage,
) -> TurnBegin {
    begin_bound(runtime, host, repo, key, wrap, language, None, false).await
}

/// Begin an already admitted managed prompt, or observe a late terminal.
/// A late writer cannot be refused; incompatible evidence poisons only
/// automatic version ownership, never the shell.
#[allow(clippy::too_many_arguments)]
pub async fn begin_bound(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    repo: &Path,
    key: &str,
    wrap: TurnWrap,
    language: MessageLanguage,
    mut work: Option<VersionWork>,
    late: bool,
) -> TurnBegin {
    let canonical = canonical(repo);
    let lock = transition(&canonical);
    let _transition = lock.lock().await;
    let lifecycle = auto::lifecycle(repo);
    if lifecycle.is_none() && work.is_none() {
        return TurnBegin::Off;
    }
    let content = lifecycle == Some(Lifecycle::Content);
    let mut mixed = false;
    if late && let Some(candidate) = work.as_ref() {
        if candidate.admit_turn(&canonical).await.is_err() {
            mixed = true;
            work = None;
        }
    }
    let prior = periods()
        .get(&canonical)
        .map(|period| (period.work.clone(), period.mixed));
    if let Some((prior, was_mixed)) = prior {
        mixed |= was_mixed;
        if let (Some(prior), Some(candidate)) = (&prior, &work) {
            mixed |= !prior
                .compatible(candidate, &canonical)
                .await
                .unwrap_or(false);
        }
        if mixed {
            stop_mixed(&canonical);
        }
        if let Some(period) = periods().get_mut(&canonical) {
            period.mixed |= mixed;
            if period.work.is_none() && !mixed {
                period.work = work;
            }
            period.join(key, wrap);
            return if mixed {
                TurnBegin::Mixed
            } else {
                TurnBegin::Joined
            };
        }
    }
    let closed = match wrap {
        TurnWrap::Version if content && work.is_none() && !mixed => Some(
            Box::pin(auto::version(
                runtime,
                host,
                repo,
                language,
                Lifecycle::Content,
                Select::Closing(&Closing::all(std::time::Duration::ZERO)),
            ))
            .await,
        ),
        TurnWrap::Version if content && late && !mixed => Some(
            Box::pin(auto::version(
                runtime,
                host,
                repo,
                language,
                Lifecycle::Content,
                Select::Closing(&Closing::all(std::time::Duration::ZERO)),
            ))
            .await,
        ),
        _ => None,
    };
    let baseline = if mixed || (!content && work.is_none()) {
        HashMap::new()
    } else {
        match baseline(runtime, repo).await {
            Ok(baseline) => baseline,
            Err(error) => {
                tracing::warn!(
                    kind = error.kind(),
                    "changed paths before a turn unavailable"
                );
                if work.is_some() {
                    mixed = true;
                }
                HashMap::new()
            }
        }
    };
    if let Some(work) = work.as_ref().filter(|work| work.participant_source()) {
        let known = runtime.pending().peek_under(&canonical);
        let unknown = baseline
            .keys()
            .filter(|path| !super::super::policy::contains(path))
            .any(|path| {
                !known.iter().any(|registration| {
                    registration.work.is_some()
                        && registration.paths.iter().any(|claimed| {
                            super::super::version_context::physical_path(claimed)
                                .is_ok_and(|claimed| canonical.join(path).starts_with(claimed))
                        })
                })
            });
        if unknown && !work.compatible_host(&canonical).await.unwrap_or(false) {
            mixed = true;
        }
    }
    if mixed || work.as_ref().is_some_and(VersionWork::participant_source) {
        if let Err(error) = mark(&canonical) {
            tracing::warn!(
                kind = error.kind(),
                "could not retain the turn's version evidence"
            );
            mixed = true;
        }
    }
    periods().insert(
        canonical.clone(),
        Period {
            content,
            holds_groups: lifecycle.is_some(),
            work,
            mixed,
            active: HashMap::new(),
            wraps: false,
            baseline,
            editor: HashMap::new(),
            deferred: false,
        },
    );
    periods()
        .get_mut(&canonical)
        .expect("new period")
        .join(key, wrap);
    if mixed {
        stop_mixed(&canonical);
        TurnBegin::Mixed
    } else {
        TurnBegin::First { closed }
    }
}

/// The changed paths of `repo` as they are when the period starts.
async fn baseline(runtime: &GitRuntime, repo: &Path) -> Result<HashMap<String, Stamp>, GitError> {
    let cli = runtime.require_cli()?;
    let status = ops::full_status(&cli, repo).await?;
    Ok(status
        .files
        .iter()
        .map(|file| (file.path.clone(), stamp(&repo.join(&file.path))))
        .collect())
}

/// The Svode editor wrote `paths` (absolute): those of a repository with a
/// running turn keep their own groups unless the turn changes them again.
pub fn editor_wrote(paths: &[PathBuf]) {
    let mut periods = periods();
    if periods.is_empty() {
        return;
    }
    for path in paths {
        let Some(repo) = auto::repository_of(path) else {
            continue;
        };
        let repo = canonical(&repo);
        let Some(period) = periods.get_mut(&repo) else {
            continue;
        };
        let absolute = canonical(path);
        if let Ok(relative) = absolute.strip_prefix(&repo) {
            let relative = relative.to_string_lossy().replace('\\', "/");
            period.editor.insert(relative, stamp(&absolute));
        }
    }
}

/// The turn `key` ended: answered, cancelled, failed, its session ended or
/// its process was lost. After the last turn of a repository wrapped in a
/// version with content commits on, the content and system paths the turns
/// changed land as one version with a message of the 1.G templates.
pub async fn end(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    key: &str,
    language: MessageLanguage,
) -> TurnEnd {
    let Some(repository) = periods()
        .iter()
        .find(|(_, period)| period.active.contains_key(key))
        .map(|(repo, _)| repo.clone())
    else {
        return TurnEnd::Unknown;
    };
    let lock = transition(&repository);
    let _transition = lock.lock().await;
    {
        let mut all = periods();
        let Some(period) = all.get_mut(&repository) else {
            return TurnEnd::Unknown;
        };
        if !period.active.contains_key(key) {
            return TurnEnd::Unknown;
        }
        if period.active.len() > 1 {
            period.active.remove(key);
            return TurnEnd::Continuing { repository };
        }
    }
    let _closing = ClosingGuard::new(&repository);
    let mut period = periods()
        .remove(&repository)
        .expect("period of the last turn");
    period.active.remove(key);
    let deferred = period.deferred;
    let version = finish_period(runtime, host, &repository, period, language).await;
    let deferred = deferred || _closing.deferred();
    TurnEnd::Ended {
        repository,
        version,
        deferred,
    }
}

async fn finish_period(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    repo: &Path,
    period: Period,
    language: MessageLanguage,
) -> Result<usize, GitError> {
    let cli = runtime.require_cli()?;
    if period.mixed {
        let lock = runtime.get_lock(repo).await;
        let _guard = lock.lock().await;
        let dirty = ops::full_status(&cli, repo).await?;
        if !dirty
            .files
            .iter()
            .any(|file| !super::super::policy::contains(&file.path))
        {
            unmark(repo)?;
            return Ok(0);
        }
        let ambiguous = dirty
            .files
            .iter()
            .filter(|file| period.changed(repo, &file.path))
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        runtime
            .pending()
            .mark_mixed(repo, &ambiguous, period.work.as_ref());
        turns().retained.lock().unwrap().remove(&canonical(repo));
        stop_mixed(repo);
        return Err(GitError::VersionAuthorConflict);
    }
    let wrap = period.wraps && period.content && auto::enabled(repo);
    if wrap {
        let changed = |path: &str| period.changed(repo, path);
        let close = Box::pin(auto::version(
            runtime,
            host,
            repo,
            language,
            Lifecycle::Content,
            Select::Turn(&changed),
        ));
        let result = CLOSING_REPOSITORY
            .scope(canonical(repo), async {
                match period.work.as_ref() {
                    Some(work) => work.scope(close).await,
                    None => close.await,
                }
            })
            .await;
        match result {
            Ok(AutoVersions::Done { commits, .. }) => {
                retain_unclosed(runtime, &cli, repo, &period).await?;
                return Ok(commits);
            }
            result => {
                // A refused/held closure must retry the same period and
                // retain its accepted author, rather than become watcher work.
                if period.work.is_some() {
                    periods().insert(canonical(repo), period);
                }
                return result.map(|_| 0);
            }
        }
    }
    // AgentCommits and policy-off turns create no automatic version.
    retain_unclosed(runtime, &cli, repo, &period).await?;
    Ok(0)
}

async fn retain_unclosed(
    runtime: &GitRuntime,
    cli: &GitCli,
    repo: &Path,
    period: &Period,
) -> Result<(), GitError> {
    let Some(work) = period.work.as_ref() else {
        return Ok(());
    };
    let dirty = ops::full_status(cli, repo)
        .await?
        .files
        .into_iter()
        .filter(|file| !super::super::policy::contains(&file.path))
        .collect::<Vec<_>>();
    let paths = dirty
        .iter()
        .filter(|file| period.changed(repo, &file.path))
        .map(|file| file.path.clone())
        .collect::<BTreeSet<_>>();
    if !paths.is_empty() {
        work.scope(async {
            runtime.pending().record(
                repo,
                None,
                paths.iter().map(|path| repo.join(path)).collect(),
            );
        })
        .await;
    }
    let root = canonical(repo);
    let remaining = runtime
        .pending()
        .peek_under(repo)
        .into_iter()
        .filter(|registration| {
            registration
                .work
                .as_ref()
                .is_some_and(|registered| registered.same_work(work))
        })
        .flat_map(|registration| registration.paths)
        .filter(|path| {
            super::super::access::local_repository_root(path)
                .ok()
                .as_ref()
                == Some(&root)
        })
        .collect::<Vec<_>>();
    work.narrow_turn(repo, &remaining).await?;
    let previous = turns()
        .retained
        .lock()
        .unwrap()
        .get(&root)
        .cloned()
        .unwrap_or_default();
    let mut retained = dirty
        .iter()
        .filter(|file| previous.contains(&file.path))
        .map(|file| file.path.clone())
        .collect::<BTreeSet<_>>();
    if work.participant_source() {
        retained.extend(paths);
    }
    if retained.is_empty() {
        if marker_path(repo)?.exists() {
            unmark(repo)?;
        }
    } else {
        mark(repo)?;
        turns().retained.lock().unwrap().insert(root, retained);
    }
    Ok(())
}

/// Revisit a closed but refused period using its original authority.
pub(crate) async fn retry_closed(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    repo: &Path,
    language: MessageLanguage,
) -> Option<Result<AutoVersions, GitError>> {
    let repo = canonical(repo);
    let lock = transition(&repo);
    let _transition = lock.lock().await;
    if !periods()
        .get(&repo)
        .is_some_and(|period| period.active.is_empty())
    {
        return None;
    }
    let _closing = ClosingGuard::new(&repo);
    let period = periods().remove(&repo)?;
    if let Some(work) = period.work.as_ref() {
        if let Err(error) = work.recover_for_closing(&repo).await {
            periods().insert(repo.clone(), period);
            return Some(Err(error));
        }
    }
    let deferred = period.deferred;
    let result = finish_period(runtime, host, &repo, period, language).await;
    if result.is_ok() && (deferred || _closing.deferred()) {
        host.schedule_auto_sync(&repo);
    }
    Some(result.map(|commits| AutoVersions::Done {
        commits,
        next: None,
    }))
}

/// The keys of the turns running now, for a host that reconciles its own
/// view of them.
pub fn running() -> BTreeSet<String> {
    periods()
        .values()
        .flat_map(|period| period.active.keys().cloned())
        .collect()
}
