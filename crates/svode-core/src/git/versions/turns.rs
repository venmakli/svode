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
    // The period can start with GitConfig and later admit a participant
    // with an equivalent effective identity. Durability is independent
    // of the first retained snapshot.
    participant_works: BTreeSet<u64>,
    /// Running turns by host key, with their own original admitted Work.
    /// Late observed turns have no original managed caller context. The
    /// grouped version still belongs to the existing period work above.
    active: HashMap<String, Option<VersionWork>>,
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
    fn join(&mut self, key: &str, wrap: TurnWrap, original: Option<VersionWork>) {
        self.active.entry(key.to_owned()).or_insert(original);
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
    durable: Mutex<HashMap<PathBuf, DurableClaims>>,
    closing: Mutex<HashMap<PathBuf, bool>>,
}

/// Participant permits keep the marker live across delayed groups, not
/// just turns. Released claims are in-process evidence for clearing a
/// completed/no-op scope without annexing unrelated watcher work. Only
/// the presence of a marker, never these identities or paths, is durable.
#[derive(Default)]
struct DurableClaims {
    live: HashMap<u64, BTreeSet<PathBuf>>,
    released: HashMap<u64, BTreeSet<PathBuf>>,
}

pub(crate) fn record_durable_admission(
    repo: &Path,
    id: u64,
    paths: &BTreeSet<PathBuf>,
) -> Result<Option<BTreeSet<PathBuf>>, GitError> {
    let repo = canonical(repo);
    let mut durable = turns().durable.lock().unwrap();
    // Failure to persist evidence refuses admission before source mutation.
    mark(&repo)?;
    Ok(durable
        .entry(repo)
        .or_default()
        .live
        .insert(id, paths.clone()))
}

pub(crate) fn rollback_durable_admission(
    repo: &Path,
    id: u64,
    previous: Option<BTreeSet<PathBuf>>,
) {
    if let Some(claims) = turns().durable.lock().unwrap().get_mut(&canonical(repo)) {
        if let Some(previous) = previous {
            claims.live.insert(id, previous);
        } else {
            claims.live.remove(&id);
        }
    }
}

pub(crate) fn release_durable_admission(repo: &Path, id: u64) {
    let repo = canonical(repo);
    let mut durable = turns().durable.lock().unwrap();
    let Some(claims) = durable.get_mut(&repo) else {
        return;
    };
    if let Some(paths) = claims.live.remove(&id) {
        if !paths.is_empty() {
            claims.released.insert(id, paths);
        }
    }
    if claims.live.is_empty()
        && claims.released.values().all(BTreeSet::is_empty)
        && !turns().retained.lock().unwrap().contains_key(&repo)
        && !turns().stopped.lock().unwrap().contains(&repo)
    {
        // A completed scope was explicitly proved clean before its final
        // reference dropped. No other accepted work needs this marker.
        if let Ok(path) = marker_path(&repo) {
            match std::fs::remove_file(path) {
                Ok(()) => {
                    durable.remove(&repo);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    durable.remove(&repo);
                }
                Err(error) => tracing::warn!(%error, "could not clear settled version evidence"),
            }
        }
    }
}

pub(crate) fn replace_durable_scope(repo: &Path, id: u64, paths: BTreeSet<PathBuf>) {
    if let Some(claims) = turns().durable.lock().unwrap().get_mut(&canonical(repo)) {
        if let Some(scope) = claims.live.get_mut(&id) {
            *scope = paths;
        } else if let Some(scope) = claims.released.get_mut(&id) {
            *scope = paths;
        }
    }
}

fn scope_contains(scope: &BTreeSet<PathBuf>, path: &str) -> bool {
    let path = Path::new(path);
    scope
        .iter()
        .any(|own| path.starts_with(own) || own.starts_with(path))
}

#[cfg(test)]
pub(crate) fn forget_live_evidence(repo: &Path) {
    let repo = canonical(repo);
    turns().durable.lock().unwrap().remove(&repo);
    turns().retained.lock().unwrap().remove(&repo);
    turns().stopped.lock().unwrap().remove(&repo);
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
    let root = canonical(repo);
    let mut durable = turns().durable.lock().unwrap();
    let keep = if let Some(claims) = durable.get_mut(&root) {
        claims.released.clear();
        !claims.live.is_empty()
    } else {
        false
    };
    if !keep {
        let path = marker_path(repo)?;
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        durable.remove(&root);
    }
    turns().retained.lock().unwrap().remove(&root);
    turns().stopped.lock().unwrap().remove(&root);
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
    let stopped = turns().stopped.lock().unwrap().contains(&repo);
    let retained = turns()
        .retained
        .lock()
        .unwrap()
        .get(&repo)
        .cloned()
        .unwrap_or_default();
    if !stopped && !marker_path(&repo)?.exists() {
        return Ok(false);
    }
    // No status read on the ordinary live-permit path.
    if !stopped
        && turns()
            .durable
            .lock()
            .unwrap()
            .get(&repo)
            .is_some_and(|claims| !claims.live.is_empty() && claims.released.is_empty())
    {
        return Ok(false);
    }
    let mut dirty = ops::full_status(cli, &repo)
        .await?
        .files
        .into_iter()
        .map(|file| file.path)
        .filter(|path| !super::super::policy::contains(path))
        .collect::<Vec<_>>();
    if dirty.is_empty()
        && super::super::branch::operation_in_progress(cli, &repo).await?
            == Some(super::super::branch::GitOperation::Merge)
    {
        dirty.push(".".into());
    }
    if dirty.is_empty() {
        unmark(&repo)?;
        return Ok(false);
    }
    if stopped {
        return Ok(true);
    }
    let evidence = {
        let mut durable = turns().durable.lock().unwrap();
        durable.get_mut(&repo).map(|claims| {
            // A dropped request has no live registered Work. Retain its
            // marker until its scope is clean, but do not change the
            // in-process classification of unregistered watcher paths.
            // Registered dirty groups retain the Work itself.
            claims
                .released
                .retain(|_, scope| dirty.iter().any(|path| scope_contains(scope, path)));
            !claims.live.is_empty() || !claims.released.is_empty()
        })
    };
    match evidence {
        None if retained.is_empty() => {
            // Never reconstruct a participant from filesystem notifications
            // or treat an orphan marker as ordinary watcher work.
            stop_mixed(&repo);
            Ok(true)
        }
        Some(false) if retained.is_empty() => {
            unmark(&repo)?;
            Ok(false)
        }
        _ => Ok(false),
    }
}

/// Only the task closing the accepted period may commit while its
/// closing guard is held. A concurrent admitted writer (including an
/// explicit review begun earlier) must wait until the period settles.
pub(crate) async fn commit_allowed(
    cli: &GitCli,
    repo: &Path,
    reviewed: bool,
) -> Result<(), GitError> {
    let repo = canonical(repo);
    if turns().closing.lock().unwrap().contains_key(&repo) {
        return if CLOSING_REPOSITORY
            .try_with(|closing| closing == &repo)
            .unwrap_or(false)
        {
            Ok(())
        } else {
            Err(GitError::VersionAuthorConflict)
        };
    }
    // The earlier explicit-review precheck may have happened before a
    // late terminal was observed. A live mixed period must refuse even
    // that already-scoped review at the actual writer boundary.
    if periods().get(&repo).is_some_and(|period| period.mixed) {
        return Err(GitError::VersionAuthorConflict);
    }
    if !reviewed && author_stop(cli, &repo).await? {
        return Err(GitError::VersionAuthorConflict);
    }
    Ok(())
}

/// Explicit review is allowed only after the work ended, not while an
/// inseparable period is still writing. It never starts an agent again.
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
    let dirty = ops::full_status(cli, &repo)
        .await?
        .files
        .into_iter()
        .map(|file| file.path)
        .filter(|path| !super::super::policy::contains(path))
        .collect::<Vec<_>>();
    // The current explicit save completed its own scope, not another
    // still-running participant's permit.
    if let Some(id) = VersionWork::current().and_then(|work| work.durable_work_id()) {
        let mut durable = turns().durable.lock().unwrap();
        if let Some(scope) = durable
            .get_mut(&repo)
            .and_then(|claims| claims.live.get_mut(&id))
        {
            if !dirty.iter().any(|path| scope_contains(scope, path)) {
                scope.clear();
            }
        }
    }
    if dirty.is_empty() {
        unmark(&repo)?;
        return Ok(());
    }
    {
        let mut retained = turns().retained.lock().unwrap();
        if let Some(paths) = retained.get_mut(&repo) {
            paths.retain(|path| dirty.contains(path));
            if paths.is_empty() {
                retained.remove(&repo);
            }
        }
    }
    // Same inspection as admission and the watcher. Other live permits
    // keep their marker; only their own successful settlement removes it.
    let _ = author_stop(cli, &repo).await?;
    Ok(())
}

/// The exact current accepted context for a verified managed launch only.
pub fn work_for_turn(key: &str) -> Option<VersionWork> {
    periods()
        .values()
        .find(|period| period.active.contains_key(key))
        .and_then(|period| period.work.clone())
}

/// The native managed route already proved the original Work directory.
/// Reuse that exact repository's current turn, never a coincidental key
/// in another physical repository or a new author context.
pub fn work_for_turn_at(key: &str, cwd: &Path) -> Option<VersionWork> {
    let repository = canonical(&auto::repository_of(cwd)?);
    periods()
        .get(&repository)
        .filter(|period| !period.mixed)
        .and_then(|period| period.active.get(key))
        .and_then(Clone::clone)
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
    // The grouped version may have another compatible Work, and the
    // existing late observer can supply a GitConfig fallback. Neither is
    // the actual managed caller's original accepted Work.
    let original = if late { None } else { work.clone() };
    let participant_id = work.as_ref().and_then(VersionWork::participant_work_id);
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
        if participant_id.is_some() && mark(&canonical).is_err() {
            mixed = true;
        }
        if mixed {
            stop_mixed(&canonical);
        }
        if let Some(period) = periods().get_mut(&canonical) {
            period.mixed |= mixed;
            period.participant_works.extend(participant_id);
            if period.work.is_none() && !mixed {
                period.work = work;
            }
            period.join(key, wrap, original);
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
            participant_works: participant_id.into_iter().collect(),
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
        .join(key, wrap, original);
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
            let ended = period.active.remove(key);
            drop(all);
            drop(ended);
            return TurnEnd::Continuing { repository };
        }
    }
    let _closing = ClosingGuard::new(&repository);
    let mut period = periods()
        .remove(&repository)
        .expect("period of the last turn");
    period.active.remove(key);
    let deferred = period.deferred;
    let source = period.work.clone();
    let version = finish_period(runtime, host, &repository, period, language).await;
    let deferred = deferred || _closing.deferred();
    if deferred
        && version.is_ok()
        && let Some(source) = source
    {
        host.record_sync_context(&repository, std::slice::from_ref(&source));
    }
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
    if !period.participant_works.is_empty() {
        retained.extend(paths);
        let registrations = runtime.pending().peek_under(repo);
        for id in &period.participant_works {
            let scope = registrations
                .iter()
                .filter(|registration| {
                    registration
                        .work
                        .as_ref()
                        .and_then(VersionWork::participant_work_id)
                        == Some(*id)
                })
                .flat_map(|registration| registration.paths.iter())
                .filter_map(|path| super::super::version_context::physical_path(path).ok())
                .filter_map(|path| path.strip_prefix(&root).ok().map(Path::to_owned))
                .collect();
            // The period transferred its arbitrary-repository scope to the
            // actual remaining groups. A compatible join may have already
            // released its own Work but must not lose the period marker.
            replace_durable_scope(repo, *id, scope);
        }
    }
    if retained.is_empty() {
        turns().retained.lock().unwrap().remove(&root);
        let _ = author_stop(cli, repo).await?;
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
    let source = period.work.clone();
    let result = finish_period(runtime, host, &repo, period, language).await;
    if result.is_ok() && (deferred || _closing.deferred()) {
        if let Some(source) = source {
            host.record_sync_context(&repo, std::slice::from_ref(&source));
        }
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
