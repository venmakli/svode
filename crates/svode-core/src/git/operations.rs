use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, OnceCell, futures::Notified, watch};

use super::GitError;
use super::{
    branch::{PseudoRef, read_pseudo_ref},
    cli::GitCli,
    flow::{PublicationStatus, SyncReport},
    ops::GitStatus,
};

/// Preserve the original IPC error and kind while sharing a terminal outcome.
#[derive(Debug, Clone)]
pub struct SharedError(Arc<GitError>);

impl From<GitError> for SharedError {
    fn from(error: GitError) -> Self {
        Self(Arc::new(error))
    }
}
impl std::ops::Deref for SharedError {
    type Target = GitError;
    fn deref(&self) -> &GitError {
        &self.0
    }
}
impl std::fmt::Display for SharedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl Serialize for SharedError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    Sync {
        background: bool,
    },
    /// A background sync of the revision the fetch for the counters observed
    /// inside the rhythm's gap: no light check of the remote (DF-285).
    SyncObserved,
    /// A Space sync whose parent step only records the pointer: the project
    /// publishes once, after every Space it waits for.
    PublishSpace {
        background: bool,
    },
    Push,
    Publish,
    /// Abandon the merge a sync stopped in (`git merge --abort`).
    AbortMerge,
    /// Abort the stopped rebase, cherry-pick, revert or sequencer (1.F);
    /// `expected_head` is the HEAD of the commits the confirmation listed
    /// for a sequence (DF-282).
    AbortOperation {
        expected_head: Option<String>,
    },
    /// Resolved paths relative to the requested path; distinct sets never coalesce.
    Resolve {
        paths: Vec<String>,
    },
    /// Merge the conflicted Svode service files of a merge by the rule set
    /// (all, or the repository-relative `paths`), then continue the merge.
    MergeServiceFiles {
        paths: Option<Vec<String>>,
    },
    /// Resolve the conflicted text file at the repository-relative `path`
    /// by the person's choice, then continue the merge (1.F).
    ResolveFile {
        path: String,
        resolution: super::conflict_file::FileResolution,
    },
    FetchStatus,
    InspectPublication,
    RetryParent {
        head: String,
        parent: PathBuf,
        target: String,
    },
}

impl Intent {
    pub fn reader(&self) -> bool {
        matches!(self, Self::FetchStatus | Self::InspectPublication)
    }

    fn covers(&self, other: &Self) -> bool {
        self == other
            || matches!(
                (self, other),
                (
                    Self::Sync { background: false },
                    Self::Sync { background: true }
                ) | (Self::Sync { .. }, Self::SyncObserved)
                    | (
                        Self::PublishSpace { background: false },
                        Self::PublishSpace { background: true }
                    )
            )
    }

    pub fn background(&self) -> bool {
        matches!(
            self,
            Self::Sync { background: true }
                | Self::SyncObserved
                | Self::PublishSpace { background: true }
        )
    }

    pub fn admitted(&self, repo: &Path) -> bool {
        !self.background() || super::policy::effective_user_policy(repo).auto_sync
    }

    fn reserves_parent(&self) -> bool {
        matches!(
            self,
            Self::Sync { .. }
                | Self::SyncObserved
                | Self::PublishSpace { .. }
                | Self::Resolve { .. }
                | Self::MergeServiceFiles { .. }
                | Self::ResolveFile { .. }
                | Self::RetryParent { .. }
        )
    }
}

#[derive(Debug, Clone)]
pub enum Output {
    Sync(SyncReport),
    Status(GitStatus),
    Parent(PublicationStatus),
    Inspection(super::readers::PublicationRead),
}

/// Local observations only; never a replacement for publication's remote proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub target: String,
    pub transport: String,
    pub head: String,
    refs: String,
    branch: String,
    pseudo_refs: String,
    ordinary_sources: bool,
}

fn transport_hash(branch: &str, config: &str) -> Sha256 {
    let mut hash = Sha256::new();
    let branch_ref = branch.trim();
    let branch_name = branch_ref.strip_prefix("refs/heads/").unwrap_or_default();
    let remote_key = format!("branch.{branch_name}.remote");
    let merge_key = format!("branch.{branch_name}.merge");
    let entries = config
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .collect::<Vec<_>>();
    let default_tracking = !branch_name.is_empty()
        && entries.iter().all(|entry| {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            (key != remote_key || value == "origin") && (key != merge_key || value == branch_ref)
        });
    // First publish installs origin/current-branch tracking. That does not
    // change the target already selected by the no-upstream sync intent.
    for entry in entries {
        let key = entry.split_once('\n').map(|(key, _)| key).unwrap_or(entry);
        if default_tracking && (key == remote_key || key == merge_key) {
            continue;
        }
        hash.update(entry.as_bytes());
        hash.update([0]);
    }
    if default_tracking {
        hash.update(b"svode-origin-current-tracking\0");
    }
    hash.update(branch.as_bytes());
    hash
}

pub async fn read_transport(cli: &GitCli, repo: &Path) -> Result<String, GitError> {
    let (branch, config) = tokio::join!(
        cli.exec(repo, &["symbolic-ref", "-q", "HEAD"]),
        cli.exec_redacted(repo, &["config", "--null", "--list"]),
    );
    let (branch, config) = (branch?, config?);
    if config.exit_code != 0 || branch.exit_code > 1 {
        return Err(target_changed(repo));
    }
    Ok(format!(
        "{:x}",
        transport_hash(&branch.stdout, &config.stdout).finalize()
    ))
}

/// Pseudo-refs of operations and fetches the snapshot observes, read as refs:
/// with reftable most of them are not files in `.git`.
const PSEUDO_REFS: [&str; 6] = [
    "ORIG_HEAD",
    "FETCH_HEAD",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
];

async fn read_pseudo_refs(cli: &GitCli, repo: &Path) -> Result<[PseudoRef; 6], GitError> {
    let read = |name| read_pseudo_ref(cli, repo, name);
    let [orig, fetch, merge, pick, revert, rebase] = PSEUDO_REFS;
    let refs = tokio::join!(
        read(orig),
        read(fetch),
        read(merge),
        read(pick),
        read(revert),
        read(rebase),
    );
    Ok([refs.0?, refs.1?, refs.2?, refs.3?, refs.4?, refs.5?])
}

impl Snapshot {
    pub async fn read(cli: &GitCli, repo: &Path) -> Result<Self, GitError> {
        let (branch, config, refs, git_dir, index, pseudo_refs) = tokio::join!(
            cli.exec(repo, &["symbolic-ref", "-q", "HEAD"]),
            cli.exec_redacted(repo, &["config", "--null", "--list"]),
            cli.exec(repo, &["show-ref", "--head"]),
            cli.exec(repo, &["rev-parse", "--absolute-git-dir"]),
            cli.exec(repo, &["ls-files", "--stage", "-z"]),
            read_pseudo_refs(cli, repo),
        );
        let (branch, config, refs, git_dir, index, pseudo_refs) =
            (branch?, config?, refs?, git_dir?, index?, pseudo_refs?);
        if config.exit_code != 0 || branch.exit_code > 1 {
            return Err(target_changed(repo));
        }
        let mut hash = transport_hash(&branch.stdout, &config.stdout);
        let transport = format!("{:x}", hash.clone().finalize());
        match std::fs::read(repo.join(".gitmodules")) {
            Ok(bytes) => hash.update(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if refs.exit_code > 1 {
            return Err(target_changed(repo));
        }
        let head = refs
            .stdout
            .lines()
            .find_map(|line| line.strip_suffix(" HEAD"))
            .unwrap_or_default()
            .to_owned();
        if git_dir.exit_code != 0 {
            return Err(target_changed(repo));
        }
        // A custom source expression (including a pseudo-ref or legacy remote
        // definition) is shared only against the exact admitted observation.
        let no_legacy_definitions = ["remotes", "branches"].iter().all(|name| {
            match std::fs::read_dir(Path::new(git_dir.stdout.trim()).join(name)) {
                Ok(mut entries) => entries.next().is_none(),
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            }
        });
        let ordinary_sources = no_legacy_definitions
            && config.stdout.split('\0').all(|entry| {
                let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
                !(key.starts_with("remote.")
                    && (key.ends_with(".push") || key.ends_with(".mirror")))
                    && (key != "push.default" || matches!(value, "simple" | "current" | "upstream"))
            });
        let mut pseudo = Sha256::new();
        for (name, state) in PSEUDO_REFS.iter().zip(pseudo_refs) {
            match state {
                PseudoRef::Present(oid) => {
                    pseudo.update(name);
                    pseudo.update(oid);
                }
                PseudoRef::Absent => {}
                PseudoRef::Unreadable => return Err(target_changed(repo)),
            }
        }
        // Cached stat data and index extensions can change during a reader's
        // git status; only the actual staged entries are part of generation.
        if index.exit_code != 0 {
            return Err(target_changed(repo));
        }
        pseudo.update(index.stdout.as_bytes());
        Ok(Self {
            target: format!("{:x}", hash.finalize()),
            transport,
            head,
            refs: refs.stdout,
            branch: branch.stdout.trim().into(),
            pseudo_refs: format!("{:x}", pseudo.finalize()),
            ordinary_sources,
        })
    }

    pub fn same_remote_observation(&self, observed: &Self) -> bool {
        let refs = |snapshot: &Self| {
            snapshot
                .refs
                .lines()
                .filter(|line| {
                    let name = line.split_once(' ').map(|(_, name)| name).unwrap_or("");
                    name != "HEAD" && name != snapshot.branch
                })
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        self.target == observed.target
            && self.branch == observed.branch
            && refs(self) == refs(observed)
    }

    // Only the current branch and remote tracking refs may have changed in our
    // own successful pull/push. Other sources require another admitted pass.
    pub fn publication_covers(&self, before: &Self, published: &str) -> bool {
        let other_refs = |s: &Self| {
            s.refs
                .lines()
                .filter(|line| {
                    let name = line.split_once(' ').map(|(_, name)| name).unwrap_or("");
                    name != "HEAD" && name != s.branch && !name.starts_with("refs/remotes/")
                })
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        self.ordinary_sources
            && before.ordinary_sources
            && self.head == published
            && self.target == before.target
            && other_refs(self) == other_refs(before)
    }
}

pub fn target_changed(repo: &Path) -> GitError {
    GitError::PublicationBlocked {
        repository: repo.to_string_lossy().into_owned(),
        reason: super::publication::PublicationBlockReason::TargetChanged,
    }
}

#[derive(Clone)]
pub struct Request {
    pub repo: PathBuf,
    pub intent: Intent,
    pub snapshot: Snapshot,
    pub parent: Option<(PathBuf, Option<Snapshot>)>,
    pub previous: Option<Completion>,
    pub(crate) work: Option<super::version_context::VersionWork>,
    project: Option<PathBuf>,
}

#[derive(Clone)]
pub struct ParentEvidence {
    pub repo: PathBuf,
    pub before: Snapshot,
    pub after: Snapshot,
    pub result: super::sync::SyncResult,
    pub background: bool,
    pub remote_status: Option<GitStatus>,
}

#[derive(Clone)]
pub struct Completion {
    pub result: Result<Output, SharedError>,
    pub before: Snapshot,
    pub after: Snapshot,
    pub parent: Option<ParentEvidence>,
    pub read_sync: Option<SyncReport>,
}

impl Completion {
    pub fn sync_report(&self) -> Option<&SyncReport> {
        match &self.result {
            Ok(Output::Sync(report)) => Some(report),
            _ => self.read_sync.as_ref(),
        }
    }
}

struct Flight {
    request: Request,
    result: watch::Sender<Option<Completion>>,
    /// The repository after the completion, read once for all the requests
    /// that waited for it, however many they are.
    settled: OnceCell<Result<Snapshot, SharedError>>,
    /// Whether a completed publication inspection is still current, read
    /// once for all the inspections that waited for it.
    inspection: OnceCell<Result<bool, SharedError>>,
}

impl Flight {
    async fn wait(&self) -> Result<Completion, SharedError> {
        let mut receiver = self.result.subscribe();
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return Ok(result);
            }
            receiver
                .changed()
                .await
                .map_err(|_| GitError::General("Git operation stopped".into()))?;
        }
    }

    async fn settled(&self, cli: &GitCli) -> Result<Snapshot, SharedError> {
        self.settled
            .get_or_init(|| async {
                Snapshot::read(cli, &self.request.repo)
                    .await
                    .map_err(SharedError::from)
            })
            .await
            .clone()
    }

    async fn inspection_current(
        &self,
        cli: &GitCli,
        read: &super::readers::PublicationRead,
    ) -> Result<bool, SharedError> {
        self.inspection
            .get_or_init(|| async { read.is_current(cli).await.map_err(SharedError::from) })
            .await
            .clone()
    }
}

#[derive(Default)]
struct Queue {
    flights: HashMap<PathBuf, Arc<Flight>>,
    /// Requests that have neither started an operation nor returned, by
    /// repository and arrival: only the earliest of a repository starts its
    /// next operation, so a later request never overtakes a waiting one.
    turns: HashMap<PathBuf, BTreeSet<u64>>,
    arrivals: u64,
}

enum Step<'a> {
    Wait(Vec<Arc<Flight>>),
    Turn(Notified<'a>),
    Start(Arc<Flight>),
}

#[derive(Default)]
pub struct Operations {
    /// Held only to look at or change the queue, never across a Git read.
    queue: Mutex<Queue>,
    /// Signalled when an operation starts or ends or a request leaves its turn.
    changed: Notify,
}

/// The place of a request in the arrival order of its repository, left when
/// the request starts its operation, returns or its caller goes away.
struct Turn<'a> {
    owner: &'a Operations,
    repo: PathBuf,
    arrival: u64,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut queue = self.owner.queue();
        if let Some(turns) = queue.turns.get_mut(&self.repo) {
            turns.remove(&self.arrival);
            if turns.is_empty() {
                queue.turns.remove(&self.repo);
            }
        }
        drop(queue);
        self.owner.changed.notify_waiters();
    }
}

impl Operations {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn arrive(&self, repo: &Path) -> Turn<'_> {
        let mut queue = self.queue();
        queue.arrivals += 1;
        let arrival = queue.arrivals;
        queue
            .turns
            .entry(repo.to_path_buf())
            .or_default()
            .insert(arrival);
        Turn {
            owner: self,
            repo: repo.to_path_buf(),
            arrival,
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_parent_reader(&self, parent: &Path) {
        let parent = std::fs::canonicalize(parent).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                if self.queue().flights.values().any(|f| {
                    f.request
                        .parent
                        .as_ref()
                        .is_some_and(|(root, _)| root == &parent)
                        && f.result.receiver_count() >= 2
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("parent waiter did not register");
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_readers(&self, repo: &Path, count: usize) {
        let repo = std::fs::canonicalize(repo).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                if self
                    .queue()
                    .flights
                    .get(&repo)
                    .is_some_and(|f| f.result.receiver_count() >= count)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("operation waiters did not register");
    }

    /// The executing task outlives any one IPC caller. Completed flights are
    /// removed; only callers already waiting on them retain their evidence.
    pub async fn run<F, Fut>(
        self: &Arc<Self>,
        cli: GitCli,
        path: &Path,
        intent: Intent,
        execute: F,
    ) -> Result<Output, SharedError>
    where
        F: FnOnce(Request) -> Fut + Send + 'static,
        Fut: Future<Output = Completion> + Send + 'static,
    {
        let work = super::version_context::VersionWork::current();
        let project = super::version_context::project_boundary();
        let repo = super::access::resolve_repository(&cli, path).await?;
        // The arrival, not the end of the reads below, orders the requests
        // of a repository. The reads take no lock shared with other
        // repositories or with the requests already waiting.
        let turn = self.arrive(&repo);
        let original = Snapshot::read(&cli, &repo).await?;
        let parent = if intent.reserves_parent() {
            match super::branch::parent(&cli, &repo)
                .await?
                .filter(|parent| super::version_context::project_contains(parent))
            {
                Some(parent) => Some((parent.clone(), Snapshot::read(&cli, &parent).await.ok())),
                None => None,
            }
        } else {
            None
        };
        let mut snapshot = original.clone();
        let mut previous = None;
        loop {
            let step = {
                let mut queue = self.queue();
                let waiting = if let Some(flight) = queue.flights.get(&repo) {
                    vec![flight.clone()]
                } else {
                    queue
                        .flights
                        .values()
                        .filter(|flight| {
                            flight
                                .request
                                .parent
                                .as_ref()
                                .is_some_and(|(root, _)| root == &repo)
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                };
                if !waiting.is_empty() {
                    Step::Wait(waiting)
                } else if queue.turns.get(&repo).and_then(BTreeSet::first) != Some(&turn.arrival) {
                    Step::Turn(self.changed.notified())
                } else {
                    let (sender, _) = watch::channel(None);
                    let flight = Arc::new(Flight {
                        request: Request {
                            repo: repo.clone(),
                            intent: intent.clone(),
                            snapshot: snapshot.clone(),
                            parent: parent.clone(),
                            previous: previous.clone(),
                            work: work.clone(),
                            project: project.clone(),
                        },
                        result: sender,
                        settled: OnceCell::new(),
                        inspection: OnceCell::new(),
                    });
                    queue.flights.insert(repo.clone(), flight.clone());
                    Step::Start(flight)
                }
            };
            let mut waiting = match step {
                Step::Wait(waiting) => waiting,
                Step::Turn(notified) => {
                    notified.await;
                    continue;
                }
                Step::Start(flight) => {
                    drop(turn);
                    let owner = self.clone();
                    let worker = flight.clone();
                    let request = flight.request.clone();
                    tokio::spawn(async move {
                        let fallback = request.snapshot.clone();
                        let repo = request.repo.clone();
                        let work = request.work.clone();
                        let project = request.project.clone();
                        let result = match tokio::spawn(async move {
                            let operation = Box::pin(async {
                                let operation = Box::pin(execute(request));
                                match work {
                                    Some(work) => work.scope(operation).await,
                                    None => operation.await,
                                }
                            });
                            match project {
                                Some(project) => {
                                    super::version_context::scope_project(project, operation).await
                                }
                                None => operation.await,
                            }
                        })
                        .await
                        {
                            Ok(result) => result,
                            Err(_) => Completion {
                                result: Err(
                                    GitError::General("Git operation stopped".into()).into()
                                ),
                                before: fallback.clone(),
                                after: fallback,
                                parent: None,
                                read_sync: None,
                            },
                        };
                        {
                            let mut queue = owner.queue();
                            worker.result.send_replace(Some(result));
                            queue.flights.remove(&repo);
                        }
                        owner.changed.notify_waiters();
                    });
                    return flight.wait().await?.result;
                }
            };
            let mut completed = Vec::new();
            loop {
                for flight in &waiting[completed.len()..] {
                    completed.push(flight.wait().await?);
                }
                if waiting[0].request.repo == repo {
                    break;
                }
                let additional = self
                    .queue()
                    .flights
                    .values()
                    .filter(|flight| {
                        flight
                            .request
                            .parent
                            .as_ref()
                            .is_some_and(|(parent, _)| parent == &repo)
                            && !waiting.iter().any(|known| Arc::ptr_eq(known, flight))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if additional.is_empty() {
                    break;
                }
                waiting.extend(additional);
            }
            // Every request that waited for an operation of its repository
            // shares one read of the repository after it.
            let current = if waiting[0].request.repo == repo {
                waiting[0].settled(&cli).await?
            } else {
                Snapshot::read(&cli, &repo).await?
            };
            if waiting[0].request.repo == repo {
                let flight = &waiting[0];
                let done = &completed[0];
                let inspection_current = match &done.result {
                    Ok(Output::Inspection(read)) if intent == Intent::InspectPublication => {
                        flight.inspection_current(&cli, read).await?
                    }
                    _ => true,
                };
                if inspection_current
                    && flight.request.project == project
                    && flight.request.intent.covers(&intent)
                    && current == done.after
                    && (snapshot == done.before
                        || snapshot == flight.request.snapshot
                        || (snapshot == done.after
                            && matches!(&done.result,
                            Ok(Output::Sync(SyncReport { child: super::sync::SyncResult::Success { published_head, .. }, .. }))
                                if done.after.publication_covers(&done.before, published_head))))
                {
                    return done.result.clone();
                }
                if intent.reader()
                    && flight.request.project == project
                    && (current == done.after
                        || (intent == Intent::FetchStatus
                            && current.same_remote_observation(&done.after)))
                {
                    previous = Some(done.clone());
                }
            } else if matches!(intent, Intent::Sync { .. } | Intent::SyncObserved)
                || intent.reader()
            {
                let evidence = completed
                    .iter()
                    .map(|done| done.parent.as_ref())
                    .collect::<Option<Vec<_>>>();
                if let Some(evidence) = evidence {
                    let permitted = evidence.iter().all(|e| {
                        e.repo == repo
                            && (!e.background || intent.background() || intent.reader())
                            && e.before.target == original.target
                            && matches!(e.result, super::sync::SyncResult::Success { .. })
                    });
                    let covers_start = evidence.iter().any(|e| e.before == snapshot);
                    if permitted && covers_start {
                        if let Some(last) = evidence.iter().find(|e| e.after == current) {
                            if let super::sync::SyncResult::Success { published_head, .. } =
                                &last.result
                            {
                                if current.publication_covers(&last.before, published_head) {
                                    let report = SyncReport {
                                        child: last.result.clone(),
                                        parent: None,
                                        remote_status: last.remote_status.clone(),
                                    };
                                    if !intent.reader() {
                                        return Ok(Output::Sync(report));
                                    }
                                    previous = Some(Completion {
                                        result: Ok(Output::Sync(report)),
                                        before: last.before.clone(),
                                        after: last.after.clone(),
                                        parent: None,
                                        read_sync: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            if current.target != original.target {
                return Err(target_changed(&repo).into());
            }
            // New generations coalesce at the next admission. An incompatible
            // explicit intent keeps its authority without upgrading the old task.
            snapshot = current;
        }
    }
}
