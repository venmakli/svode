//! Author snapshot and admission for a managed version of a physical repository.
//!
//! The source is established by the runtime at the beginning of a work item,
//! not by a Git command or the device active at the time of the commit.
//! Cloning a work context retains the admitted repositories until the last
//! owner (including a deferred version writer) releases it.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use super::{
    GitError,
    cli::GitCli,
    diagnostics::{GitFailure, GitStage},
    staging,
};
use crate::runtime::identity::ProfileSnapshot;

#[derive(Clone)]
pub enum AuthorSource {
    GitConfig,
    Participant(ProfileSnapshot),
    /// Several independently accepted commits began one automatic sync.
    /// Read/publish existing history is safe, a new ambiguous version is not.
    UnresolvedMixed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    name: String,
    email: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveAuthor {
    author: Identity,
    committer: Identity,
}

impl EffectiveAuthor {
    fn participant(name: String, email: String) -> Self {
        Self {
            author: Identity { name, email },
            committer: Identity {
                name: "Svode".into(),
                email: "runtime@svode.invalid".into(),
            },
        }
    }

    /// Apply only to the process that writes a new version. No Git config,
    /// process environment, author/committer date or existing history changes.
    pub(crate) fn append_env<'a>(&'a self, env: &mut Vec<(&'a str, &'a str)>) {
        env.extend([
            ("GIT_AUTHOR_NAME", self.author.name.as_str()),
            ("GIT_AUTHOR_EMAIL", self.author.email.as_str()),
            ("GIT_COMMITTER_NAME", self.committer.name.as_str()),
            ("GIT_COMMITTER_EMAIL", self.committer.email.as_str()),
        ]);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Snapshot {
    Ready(EffectiveAuthor),
    Unavailable { failure: GitFailure, exit_code: i32 },
}

impl AuthorSource {
    async fn resolve(&self, cli: &GitCli, repository: &Path) -> Result<Snapshot, GitError> {
        if matches!(self, Self::UnresolvedMixed) {
            return Err(GitError::VersionAuthorConflict);
        }
        if let Self::Participant(profile) = self
            && let Some(profile) = &profile.profile
        {
            return Ok(Snapshot::Ready(EffectiveAuthor::participant(
                profile.name.clone(),
                profile.email.clone(),
            )));
        }
        // git var accounts for repository, global and environment precedence
        // exactly as Git does. Capture identity, not the timestamp it prints.
        let (author, committer) = tokio::try_join!(
            cli.exec_redacted(repository, &["var", "GIT_AUTHOR_IDENT"]),
            cli.exec_redacted(repository, &["var", "GIT_COMMITTER_IDENT"]),
        )?;
        for result in [&author, &committer] {
            if result.exit_code != 0 {
                return Ok(Snapshot::Unavailable {
                    failure: GitFailure::from_output(
                        repository,
                        GitStage::Commit,
                        &result.stderr,
                        false,
                    ),
                    exit_code: result.exit_code,
                });
            }
        }
        fn parse(value: &str) -> Result<Identity, GitError> {
            let (name, rest) = value
                .rsplit_once(" <")
                .ok_or_else(|| GitError::General("Cannot read effective Git identity".into()))?;
            let (email, _) = rest
                .rsplit_once("> ")
                .ok_or_else(|| GitError::General("Cannot read effective Git identity".into()))?;
            Ok(Identity {
                name: name.to_owned(),
                email: email.to_owned(),
            })
        }
        Ok(Snapshot::Ready(EffectiveAuthor {
            author: parse(&author.stdout)?,
            committer: parse(&committer.stdout)?,
        }))
    }
}

// A snapshot uses the final identity (not profile revision, device or session).
// Admission owns either the whole repository or the proven touched path/group
// boundaries. The write guard still serializes physical source writes.
pub const VERSION_AUTHORITY_ACTIVE: bool = true;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Claim {
    // An empty relative path means the entire physical repository.
    paths: BTreeSet<PathBuf>,
    owners: BTreeSet<(super::versions::GroupKind, String)>,
}

impl Claim {
    fn whole() -> Self {
        Self {
            paths: BTreeSet::from([PathBuf::new()]),
            owners: BTreeSet::new(),
        }
    }

    fn intersects(&self, other: &Self) -> bool {
        !self.owners.is_disjoint(&other.owners)
            || self.paths.iter().any(|a| {
                other
                    .paths
                    .iter()
                    .any(|b| a.starts_with(b) || b.starts_with(a))
            })
    }

    fn extend(&mut self, other: Self) {
        self.paths.extend(other.paths);
        self.owners.extend(other.owners);
    }
}

// Resolve aliases even for a target that is yet to be created or was moved.
pub(crate) fn physical_path(path: &Path) -> Result<PathBuf, GitError> {
    // Git owns the symlink entry, not its final referent. Canonicalize its
    // parent like another path, but don't follow that entry outside the repo.
    if path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
        && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
    {
        return Ok(parent.canonicalize()?.join(name));
    }
    if let Ok(path) = path.canonicalize() {
        return Ok(path);
    }
    let parent = path
        .parent()
        .ok_or_else(|| GitError::PathNotAccessible(path.display().to_string()))?;
    let name = path
        .file_name()
        .ok_or_else(|| GitError::PathNotAccessible(path.display().to_string()))?;
    Ok(physical_path(parent)?.join(name))
}

fn path_claim(repository: &Path, path: &Path) -> Result<Claim, GitError> {
    let path = if path.canonicalize().as_ref().ok() == Some(&repository.to_path_buf()) {
        repository.to_path_buf()
    } else {
        physical_path(path)?
    };
    let relative = path
        .strip_prefix(repository)
        .map_err(|_| GitError::PathNotAccessible(path.display().to_string()))?;
    let relative_string = relative.to_string_lossy().replace('\\', "/");
    Ok(Claim {
        paths: BTreeSet::from([relative.to_owned()]),
        owners: super::versions::admission_owners(repository, &relative_string, path.is_dir())
            .into_iter()
            .collect(),
    })
}

#[derive(Clone)]
struct Admission {
    snapshot: Snapshot,
    claim: Claim,
}

type WorkId = u64;
type Active = BTreeMap<PathBuf, BTreeMap<WorkId, Admission>>;

#[derive(Clone, Default)]
pub(crate) struct VersionAuthority(Arc<Mutex<Active>>);

#[derive(Clone)]
pub struct VersionWork(Arc<Work>);

impl std::fmt::Debug for VersionWork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VersionWork")
            .field("id", &self.0.id)
            .finish()
    }
}

struct Work {
    id: WorkId,
    authority: VersionAuthority,
    source: AuthorSource,
    durable: std::sync::atomic::AtomicBool,
    presets: BTreeMap<PathBuf, Snapshot>,
    project: Mutex<Option<PathBuf>>,
    cli: Option<GitCli>,
    admitted: tokio::sync::Mutex<BTreeMap<PathBuf, Admission>>,
}

impl Drop for Work {
    fn drop(&mut self) {
        let mut active = self.authority.0.lock().unwrap_or_else(|e| e.into_inner());
        for repository in self.admitted.get_mut().keys() {
            if *self.durable.get_mut() {
                super::versions::turns::release_durable_admission(repository, self.id);
            }
            if let Some(entries) = active.get_mut(repository) {
                entries.remove(&self.id);
                if entries.is_empty() {
                    active.remove(repository);
                }
            }
        }
    }
}

impl VersionAuthority {
    pub(crate) fn work(&self, source: AuthorSource, cli: Option<GitCli>) -> VersionWork {
        self.work_with_presets(source, cli, BTreeMap::new())
    }

    fn work_with_presets(
        &self,
        source: AuthorSource,
        cli: Option<GitCli>,
        presets: BTreeMap<PathBuf, Snapshot>,
    ) -> VersionWork {
        static NEXT_WORK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        VersionWork(Arc::new(Work {
            id: NEXT_WORK.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            authority: self.clone(),
            durable: std::sync::atomic::AtomicBool::new(matches!(
                source,
                AuthorSource::Participant(_)
            )),
            source,
            cli,
            presets,
            project: Mutex::new(project_boundary()),
            admitted: Default::default(),
        }))
    }
}

tokio::task_local! {
    static WORK: Option<VersionWork>;
    static REVIEW_REPOSITORY: PathBuf;
    static PROJECT_BOUNDARY: PathBuf;
}

pub async fn scope_project<F: Future>(project: PathBuf, future: F) -> F::Output {
    PROJECT_BOUNDARY.scope(project, future).await
}

pub(crate) fn project_boundary() -> Option<PathBuf> {
    PROJECT_BOUNDARY.try_with(Clone::clone).ok()
}

/// Check an admitted project scope without creating a VersionWork claim.
pub fn project_contains(path: &Path) -> bool {
    project_boundary().is_none_or(|root| {
        let root = root.canonicalize().unwrap_or(root);
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        path.starts_with(root)
    })
}

impl VersionWork {
    pub fn current() -> Option<Self> {
        WORK.try_with(Clone::clone).ok().flatten()
    }

    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        let bound = self
            .0
            .project
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // Git flows and managed turns can have large async state. The
        // optional project scope must not duplicate that state on the stack.
        let scope = Box::pin(WORK.scope(Some(self.clone()), Box::pin(future)));
        if let Some(project) = bound {
            let narrower = project_boundary().is_none_or(|current| {
                let bound = project.canonicalize().unwrap_or_else(|_| project.clone());
                let current = current.canonicalize().unwrap_or(current);
                bound.starts_with(current)
            });
            if narrower {
                return scope_project(project, scope).await;
            }
        }
        scope.await
    }

    /// A closing may check repository permission before choosing the actual
    /// group owner; that check is not itself admission of the closing caller.
    pub async fn unscoped<F: Future>(future: F) -> F::Output {
        WORK.scope(None, future).await
    }

    pub(crate) async fn reviewing<F: Future>(repo: &Path, future: F) -> F::Output {
        REVIEW_REPOSITORY.scope(repo.to_owned(), future).await
    }

    pub(crate) fn participant_source(&self) -> bool {
        matches!(self.0.source, AuthorSource::Participant(_))
    }

    pub(crate) fn participant_work_id(&self) -> Option<u64> {
        self.participant_source().then_some(self.0.id)
    }

    pub(crate) fn durable_work_id(&self) -> Option<u64> {
        self.0
            .durable
            .load(std::sync::atomic::Ordering::Acquire)
            .then_some(self.0.id)
    }

    /// A stopped merge is known accepted work even when GitConfig supplied
    /// its original identity. Persist evidence, never the identity itself.
    /// Preserve effective snapshots for a later automatic operation,
    /// without keeping the landed version's active claim during a timer.
    pub fn continuation(&self) -> Self {
        let mut snapshots = self.0.presets.clone();
        let active = self
            .0
            .authority
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for (repo, entries) in active.iter() {
            if let Some(entry) = entries.get(&self.0.id) {
                snapshots.insert(repo.clone(), entry.snapshot.clone());
            }
        }
        drop(active);
        let work = self.0.authority.work_with_presets(
            self.0.source.clone(),
            self.0.cli.clone(),
            snapshots,
        );
        let project = self
            .0
            .project
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if project.is_some() {
            *work.0.project.lock().unwrap() = project;
        }
        work
    }

    async fn source_snapshot(&self, cli: &GitCli, repository: &Path) -> Result<Snapshot, GitError> {
        if let Some(snapshot @ Snapshot::Ready(_)) = self.0.presets.get(repository) {
            return Ok(snapshot.clone());
        }
        // Missing identity is a stopped source, not an accepted alternative
        // author. A retry may recover the same source after config repair.

        self.0.source.resolve(cli, repository).await
    }

    /// Compare the prospective author/committer of a delayed operation; no
    /// repository claim is acquired by this read.
    pub async fn compatible_source(
        &self,
        other: &Self,
        repository: &Path,
    ) -> Result<bool, GitError> {
        let Some(cli) = &self.0.cli else {
            return Ok(true);
        };
        let repository = super::access::local_repository_root(repository)?;
        Ok(self.source_snapshot(cli, &repository).await?
            == other.source_snapshot(cli, &repository).await?)
    }

    pub(crate) async fn admit_merge(&self, repo: &Path) -> Result<(), GitError> {
        self.0
            .durable
            .store(true, std::sync::atomic::Ordering::Release);
        self.admit_turn(repo).await?;
        self.persist_admitted().await
    }

    /// A fast-forward creates no authored child commit, but it may produce a
    /// derived Gitlink. Admit that exact parent work before HEAD advances.
    pub(crate) async fn admit_derived_pointer(&self, repo: &Path) -> Result<(), GitError> {
        let Some(cli) = &self.0.cli else {
            return Ok(());
        };
        let Some(parent) = super::branch::parent(cli, repo)
            .await?
            .filter(|parent| project_contains(parent))
        else {
            return Ok(());
        };
        let path =
            super::path::repo_relative_from_base(&parent, repo, super::path::RootMode::Reject)?;
        self.0
            .durable
            .store(true, std::sync::atomic::Ordering::Release);
        self.admit_repository_paths(&parent, &[path]).await?;
        self.persist_admitted().await
    }

    async fn persist_admitted(&self) -> Result<(), GitError> {
        let admitted = self.0.admitted.lock().await;
        let mut marked = Vec::new();
        for (repository, admission) in admitted.iter() {
            match super::versions::turns::record_durable_admission(
                repository,
                self.0.id,
                &admission.claim.paths,
            ) {
                Ok(previous) => marked.push((repository, previous)),
                Err(error) => {
                    for (repository, previous) in marked {
                        super::versions::turns::rollback_durable_admission(
                            repository, self.0.id, previous,
                        );
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Two handles retain the very same original accepted Work.
    pub fn same_work(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// A turn may affect any path in its physical repository, including
    /// a derived parent pointer. Its admission is deliberately broad.
    pub(crate) async fn admit_turn(&self, repo: &Path) -> Result<(), GitError> {
        self.admit_paths(&[repo.to_owned()]).await
    }

    /// Once the last writer has ended, the permit no longer represents an
    /// arbitrary-repository turn. Keep its accepted snapshots for the exact
    /// remaining registered groups, without excluding unrelated groups.
    pub(crate) async fn narrow_turn(&self, repo: &Path, paths: &[PathBuf]) -> Result<(), GitError> {
        let Some(cli) = &self.0.cli else {
            return Ok(());
        };
        let repo = super::access::local_repository_root(repo)?;
        // A submodule's derived pointer remains a shared owner boundary.
        if paths.is_empty()
            || super::branch::parent(cli, &repo)
                .await?
                .is_some_and(|parent| project_contains(&parent))
        {
            return Ok(());
        }
        let mut claim = Claim::default();
        for path in paths {
            claim.extend(path_claim(&repo, path)?);
        }
        let mut admitted = self.0.admitted.lock().await;
        if let Some(current) = admitted.get_mut(&repo) {
            let mut active = self.0.authority.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = active
                .get_mut(&repo)
                .and_then(|entries| entries.get_mut(&self.0.id))
            {
                current.claim = claim.clone();
                entry.claim = claim;
            }
        }
        Ok(())
    }

    /// Admission without a proven narrower boundary. An existing admission
    /// for this work is kept, rather than widened by a repository-only access
    /// check or a later commit of its registered paths.
    pub async fn admit(
        &self,
        repositories: impl IntoIterator<Item = PathBuf>,
    ) -> Result<(), GitError> {
        if self.0.cli.is_none() {
            return Ok(());
        }
        let repositories = repositories
            .into_iter()
            .map(|repository| {
                super::access::local_repository_root(&repository).map(|repo| (repo, Claim::whole()))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        self.admit_claims(repositories, true).await
    }

    /// The owner supplies the complete planned physical touched-set before
    /// any source changes. Independent groups in the same repository can
    /// coexist only when both their paths and conservative owner boundaries
    /// are disjoint. Every repository is admitted together.
    pub async fn admit_paths(&self, paths: &[PathBuf]) -> Result<(), GitError> {
        if self.0.cli.is_none() {
            return Ok(());
        }
        let mut claims = BTreeMap::<PathBuf, Claim>::new();
        for path in paths {
            let repo = super::access::local_repository_root(path)?;
            let claim = path_claim(&repo, path)?;
            claims.entry(repo).or_default().extend(claim);
        }
        self.add_parent_claims(&mut claims).await?;
        self.admit_claims(claims, false).await
    }

    pub(crate) async fn admit_repository_paths(
        &self,
        repository: &Path,
        paths: &[String],
    ) -> Result<(), GitError> {
        if paths.is_empty() || self.0.cli.is_none() {
            return Ok(());
        }
        let repo = super::access::local_repository_root(repository)?;
        let mut claim = Claim::default();
        for path in paths {
            claim.extend(path_claim(&repo, &repo.join(path))?);
        }
        let mut claims = BTreeMap::from([(repo, claim)]);
        self.add_parent_claims(&mut claims).await?;
        self.admit_claims(claims, false).await
    }

    async fn add_parent_claims(
        &self,
        claims: &mut BTreeMap<PathBuf, Claim>,
    ) -> Result<(), GitError> {
        let Some(cli) = &self.0.cli else {
            return Ok(());
        };
        let repositories = claims.keys().cloned().collect::<Vec<_>>();
        for repo in repositories {
            if let Some(parent) = super::branch::parent(cli, &repo)
                .await?
                .filter(|parent| project_contains(parent))
            {
                // The child closure produces one derived pointer in its
                // parent. These paths cannot be separated within one child
                // if the resulting pointer would combine incompatible work.
                claims.insert(repo.clone(), Claim::whole());
                let pointer = repo
                    .strip_prefix(&parent)
                    .map_err(|_| GitError::PathNotAccessible(repo.display().to_string()))?;
                claims.entry(parent).or_default().extend(Claim {
                    paths: BTreeSet::from([pointer.to_path_buf()]),
                    owners: BTreeSet::new(),
                });
            }
        }
        Ok(())
    }

    async fn admit_claims(
        &self,
        claims: BTreeMap<PathBuf, Claim>,
        keep_existing: bool,
    ) -> Result<(), GitError> {
        let Some(cli) = &self.0.cli else {
            return Ok(());
        };
        if let Some(project) = project_boundary() {
            let mut bound = self.0.project.lock().unwrap_or_else(|e| e.into_inner());
            if bound.is_none() {
                *bound = Some(project);
            }
        }
        let mut admitted = self.0.admitted.lock().await;
        let mut pending = BTreeMap::new();
        for (repository, claim) in claims {
            if let Some(current) = admitted.get(&repository) {
                if !keep_existing {
                    let mut expanded = current.clone();
                    expanded.claim.extend(claim);
                    if expanded.claim != current.claim {
                        pending.insert(repository, expanded);
                    }
                }
            } else {
                let reviewed = REVIEW_REPOSITORY
                    .try_with(|root| root == &repository)
                    .unwrap_or(false);
                if !reviewed && super::versions::turns::author_stop(cli, &repository).await? {
                    return Err(GitError::VersionAuthorConflict);
                }
                let snapshot = self.source_snapshot(cli, &repository).await?;
                pending.insert(repository, Admission { snapshot, claim });
            }
        }

        let mut active = self.0.authority.0.lock().unwrap_or_else(|e| e.into_inner());
        for (repository, admission) in &mut pending {
            if let Some(known) = active
                .get(repository)
                .and_then(|entries| entries.get(&self.0.id))
            {
                admission.snapshot = known.snapshot.clone();
            }
        }
        for (repository, admission) in &pending {
            if has_conflict(&active, repository, self.0.id, admission) {
                return Err(GitError::VersionAuthorConflict);
            }
        }
        if let Some(id) = self.durable_work_id() {
            let mut marked = Vec::new();
            for (repository, admission) in &pending {
                match super::versions::turns::record_durable_admission(
                    repository,
                    id,
                    &admission.claim.paths,
                ) {
                    Ok(previous) => marked.push((repository, previous)),
                    Err(error) => {
                        for (repository, previous) in marked {
                            super::versions::turns::rollback_durable_admission(
                                repository, id, previous,
                            );
                        }
                        return Err(error);
                    }
                }
            }
        }
        for (repository, admission) in pending {
            active
                .entry(repository.clone())
                .or_default()
                .insert(self.0.id, admission.clone());
            admitted.insert(repository, admission);
        }
        Ok(())
    }

    async fn snapshot(&self, repository: &Path) -> Result<Snapshot, GitError> {
        self.admit([repository.to_owned()]).await?;
        let mut admitted = self.0.admitted.lock().await;
        let current = admitted.get_mut(repository).ok_or(GitError::GitNotFound)?;
        if let Some(known) = self
            .0
            .authority
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(repository)
            .and_then(|entries| entries.get(&self.0.id))
        {
            current.snapshot = known.snapshot.clone();
        }
        Ok(current.snapshot.clone())
    }

    // Only a subsequent close/retry can recover a missing identity, and
    // only from the original source. An in-flight immediate writer must
    // still fail with its accepted (unavailable) snapshot.
    pub(crate) async fn recover_for_closing(&self, repository: &Path) -> Result<(), GitError> {
        if Self::current().is_some_and(|current| Arc::ptr_eq(&current.0, &self.0)) {
            return Ok(());
        }
        let repository = super::access::local_repository_root(repository)?;
        let previous = self.snapshot(&repository).await?;
        let Some(cli) = &self.0.cli else {
            return Ok(());
        };
        if !matches!(previous, Snapshot::Unavailable { .. }) {
            return Ok(());
        }
        let snapshot = self.0.source.resolve(cli, &repository).await?;
        if matches!(snapshot, Snapshot::Ready(_)) {
            let mut admitted = self.0.admitted.lock().await;
            let current = admitted.get_mut(&repository).ok_or(GitError::GitNotFound)?;
            let mut active = self.0.authority.0.lock().unwrap_or_else(|e| e.into_inner());
            let entries = active.entry(repository.to_owned()).or_default();
            if let Some(known) = entries.get(&self.0.id)
                && matches!(known.snapshot, Snapshot::Ready(_))
            {
                current.snapshot = known.snapshot.clone();
                return Ok(());
            }
            let conflict = entries.iter().any(|(other, entry)| {
                *other != self.0.id
                    && entry.claim.intersects(&current.claim)
                    && entry.snapshot != snapshot
                    && entry.snapshot != previous
            });
            if conflict {
                return Err(GitError::VersionAuthorConflict);
            }
            for entry in entries
                .values_mut()
                .filter(|entry| entry.snapshot == previous)
            {
                entry.snapshot = snapshot.clone();
            }
            current.snapshot = snapshot;
        }
        Ok(())
    }

    pub(crate) async fn compatible_host(&self, repository: &Path) -> Result<bool, GitError> {
        let Some(cli) = &self.0.cli else {
            return Ok(true);
        };
        let repository = super::access::local_repository_root(repository)?;
        let current = {
            let admitted = self.0.admitted.lock().await;
            admitted
                .get(&repository)
                .map(|admission| admission.snapshot.clone())
        };
        let current = match current {
            Some(snapshot) => snapshot,
            None => self.0.source.resolve(cli, &repository).await?,
        };
        Ok(current == AuthorSource::GitConfig.resolve(cli, &repository).await?)
    }

    pub(crate) async fn compatible(
        &self,
        other: &Self,
        repository: &Path,
    ) -> Result<bool, GitError> {
        if Arc::ptr_eq(&self.0, &other.0) {
            return Ok(true);
        }
        let repository = super::access::local_repository_root(repository)?;
        Ok(self.snapshot(&repository).await? == other.snapshot(&repository).await?)
    }
}

fn has_conflict(active: &Active, repository: &Path, id: WorkId, admission: &Admission) -> bool {
    active.get(repository).is_some_and(|entries| {
        entries.iter().any(|(other, entry)| {
            *other != id
                && entry.snapshot != admission.snapshot
                && entry.claim.intersects(&admission.claim)
        })
    })
}

pub async fn admit_repositories(
    repositories: impl IntoIterator<Item = PathBuf>,
) -> Result<(), GitError> {
    if let Some(work) = VersionWork::current() {
        work.admit(repositories).await?;
    }
    Ok(())
}

/// Admit the owner's complete set of paths in an already resolved repository.
/// Unlike resolving each path as a filesystem target, this also keeps Gitlink
/// paths in the parent repository for pointer writers.
pub async fn admit_version_paths(repository: &Path, paths: &[String]) -> Result<(), GitError> {
    if let Some(work) = VersionWork::current() {
        let normalized = paths
            .iter()
            .map(|path| super::path::normalize_repo_relative(path, super::path::RootMode::Allow))
            .collect::<Result<Vec<_>, _>>()?;
        work.admit_repository_paths(repository, &normalized).await?;
    }
    Ok(())
}

pub async fn admit_mutation_paths(paths: &[PathBuf]) -> Result<(), GitError> {
    if let Some(work) = VersionWork::current() {
        work.admit_paths(paths).await?;
    }
    Ok(())
}

/// A derived parent version must come from the same compatible work as
/// the child versions it publishes. Do not choose the closing caller.
pub(crate) async fn delivery_work(
    works: &[VersionWork],
    repo: &Path,
) -> Result<Option<VersionWork>, GitError> {
    let Some(first) = works.first() else {
        return Ok(VersionWork::current());
    };
    for work in &works[1..] {
        if !first.compatible(work, repo).await? {
            return Err(GitError::VersionAuthorConflict);
        }
    }
    Ok(Some(first.clone()))
}

pub(crate) async fn commit_author(
    repository: &Path,
    paths: &[String],
) -> Result<Option<EffectiveAuthor>, GitError> {
    let Some(work) = VersionWork::current() else {
        return Ok(None);
    };
    let repository = super::access::local_repository_root(repository)?;
    let reviewed = REVIEW_REPOSITORY
        .try_with(|root| root == &repository)
        .unwrap_or(false);
    if let Some(cli) = &work.0.cli {
        super::versions::turns::commit_allowed(cli, &repository, reviewed).await?;
    }
    match work.snapshot(&repository).await? {
        Snapshot::Ready(author) => Ok(Some(author)),
        Snapshot::Unavailable { failure, exit_code } => Err(staging::failure_with(
            failure,
            "command_failed",
            Some(exit_code),
            paths,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{
        autocommit::{AutocommitService, SystemCommitKind},
        diagnostics::GitFailureCause,
        ops, save,
        staging_tests::{TestHost, cli, git, repo, write},
        state::GitRuntime,
        versions::{self, MessageLanguage},
        write_guard,
    };
    use crate::runtime::identity::ParticipantProfile;
    use uuid::Uuid;

    fn profile(name: &str, email: &str) -> AuthorSource {
        AuthorSource::Participant(ProfileSnapshot {
            participant_id: Uuid::new_v4(),
            profile: Some(ParticipantProfile {
                name: name.into(),
                email: email.into(),
            }),
            revision: Uuid::new_v4(),
        })
    }

    fn before_confirmation() -> AuthorSource {
        AuthorSource::Participant(ProfileSnapshot {
            participant_id: Uuid::new_v4(),
            profile: None,
            revision: Uuid::nil(),
        })
    }

    async fn author(cli: &GitCli, repo: &Path) -> String {
        git(
            cli,
            repo,
            &["show", "-s", "--format=%an|%ae|%cn|%ce", "HEAD"],
        )
        .await
        .trim_end()
        .into()
    }

    const PROFILE_AUTHOR: &str = "Participant|participant@example.test|Svode|runtime@svode.invalid";

    async fn configure(cli: &GitCli, repo: &Path, name: &str, email: &str) {
        git(cli, repo, &["config", "--local", "user.name", name]).await;
        git(cli, repo, &["config", "--local", "user.email", email]).await;
    }

    #[tokio::test]
    async fn managed_explicit_system_and_exact_writers_use_profile_without_changing_config() {
        let cli = cli();
        let runtime = Arc::new(GitRuntime::with_cli(cli.clone()));
        let project = repo(&cli, true).await;
        let root = project.path();
        // Explicitly empty identities also mask the machine's global settings.
        // A normal Git commit without the managed profile would be refused.
        configure(&cli, root, "", "").await;
        git(
            &cli,
            root,
            &["config", "--local", "user.useConfigOnly", "true"],
        )
        .await;
        assert_ne!(
            cli.exec_redacted(root, &["var", "GIT_AUTHOR_IDENT"])
                .await
                .unwrap()
                .exit_code,
            0
        );
        let config = std::fs::read(root.join(".git/config")).unwrap();
        let work = runtime.version_work(profile("Participant", "participant@example.test"));
        let host = Arc::new(TestHost::default());
        let autocommit = AutocommitService::new(runtime.clone(), host.clone());
        work.scope(async {
            work.admit([root.into()]).await.unwrap();
            write(root, "note.md", "new page\n");
            save::save(
                &runtime,
                host.as_ref(),
                Some(root),
                root,
                Some(vec!["note.md".into()]),
                MessageLanguage::En,
            )
            .await
            .unwrap();
            assert_eq!(author(&cli, root).await, PROFILE_AUTHOR);

            write(root, ".svode/AGENTS.md", "managed rules\n");
            autocommit
                .commit_system_manual_now(
                    root.into(),
                    root.into(),
                    SystemCommitKind::AgentInstructions,
                )
                .await
                .unwrap();
            assert_eq!(author(&cli, root).await, PROFILE_AUTHOR);
            write(root, "exact.md", "exact\n");
            assert!(
                ops::commit_exact_path(&cli, root, "exact.md", "Exact version")
                    .await
                    .unwrap()
            );
            assert_eq!(author(&cli, root).await, PROFILE_AUTHOR);

            // Temporary-index commit path used for case-only renames.
            write(root, "note.md", "updated page\n");
            write(root, "independent.md", "keep staged\n");
            git(&cli, root, &["add", "note.md", "independent.md"]).await;
            let paths = vec!["note.md".into()];
            let out = staging::commit_prepared(
                &cli,
                root,
                &paths,
                "Selected version",
                &super::super::diagnostics::HookTrace::new(),
            )
            .await
            .unwrap();
            assert_eq!(out.exit_code, 0, "{}", out.stderr);
            assert_eq!(author(&cli, root).await, PROFILE_AUTHOR);
            assert_eq!(
                git(&cli, root, &["diff", "--cached", "--name-only"])
                    .await
                    .trim_end(),
                "independent.md"
            );
        })
        .await;
        assert_eq!(std::fs::read(root.join(".git/config")).unwrap(), config);
        assert!(VersionWork::current().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provision_scaffold_uses_participant_without_any_host_author_configuration() {
        let fixture = tempfile::tempdir().unwrap();
        let wrapper = fixture.path().join("git");
        let executable = cli();
        let executable_path = executable
            .git_path()
            .to_string_lossy()
            .replace('\'', "'\\''");
        svode_testkit::write_executable(
            &wrapper,
            format!("#!/bin/sh\nexport GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1\nexec '{executable_path}' \"$@\"\n"),
        ).unwrap();
        let cli = GitCli::for_test(wrapper);
        let runtime = Arc::new(GitRuntime::with_cli(cli.clone()));
        let project = tempfile::tempdir().unwrap();
        let path = project.path();
        git(&cli, path, &["init"]).await;
        git(&cli, path, &["config", "user.useConfigOnly", "true"]).await;
        git(&cli, path, &["config", "commit.gpgsign", "false"]).await;
        assert_ne!(
            cli.exec_redacted(path, &["var", "GIT_AUTHOR_IDENT"])
                .await
                .unwrap()
                .exit_code,
            0
        );
        let before = std::fs::read(path.join(".git/config")).unwrap();
        let owner = runtime.version_work(profile("Participant", "participant@example.test"));
        let host = Arc::new(TestHost::default());
        let autocommit = AutocommitService::new(runtime.clone(), host);
        owner
            .scope(async {
                owner.admit([path.into()]).await.unwrap();
                crate::git::staging_tests::scaffold(path, "Provisioned");
                // Default policy must still create no version on a newly prepared
                // project. Enabling structural commits uses the same scaffold writer.
                autocommit
                    .commit_scaffold_with_readme(path.into(), path.into())
                    .await
                    .unwrap();
                assert_eq!(
                    cli.exec_redacted(path, &["rev-parse", "--verify", "HEAD"])
                        .await
                        .unwrap()
                        .exit_code,
                    128
                );
                crate::git::policy::write_user_policy(
                    path,
                    &crate::git::policy::GitUserPolicy {
                        auto_commit_structural: true,
                        ..Default::default()
                    },
                )
                .unwrap();
                autocommit
                    .commit_scaffold_with_readme(path.into(), path.into())
                    .await
                    .unwrap();
                assert_eq!(author(&cli, path).await, PROFILE_AUTHOR);
            })
            .await;
        assert_eq!(std::fs::read(path.join(".git/config")).unwrap(), before);
    }

    #[tokio::test]
    async fn explicit_submodule_pointer_and_child_commits_use_the_same_participant() {
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli.clone());
        let project = repo(&cli, true).await;
        let source = repo(&cli, true).await;
        let root = project.path();
        git(
            &cli,
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.path().to_str().unwrap(),
                "child",
            ],
        )
        .await;
        git(&cli, root, &["commit", "-m", "Register child"]).await;
        let child = root.join("child");
        configure(&cli, root, "Root host", "root-host@example.test").await;
        configure(&cli, &child, "Child host", "child-host@example.test").await;
        let work = runtime.version_work(profile("Participant", "participant@example.test"));
        work.scope(async {
            work.admit([root.to_path_buf(), child.clone()])
                .await
                .unwrap();
            write(&child, "page.md", "new child page");
            assert!(
                ops::commit_exact_path(&cli, &child, "page.md", "Save child")
                    .await
                    .unwrap()
            );
            let child_head = git(&cli, &child, &["rev-parse", "HEAD"]).await;
            assert!(
                super::super::published_pointer::commit(&cli, root, &child, child_head.trim())
                    .await
                    .unwrap()
            );
            assert_eq!(author(&cli, &child).await, PROFILE_AUTHOR);
            assert_eq!(author(&cli, root).await, PROFILE_AUTHOR);
        })
        .await;
        assert_eq!(
            git(&cli, root, &["config", "--local", "user.name"])
                .await
                .trim_end(),
            "Root host"
        );
        assert_eq!(
            git(&cli, &child, &["config", "--local", "user.name"])
                .await
                .trim_end(),
            "Child host"
        );
    }

    #[tokio::test]
    async fn preconfirmation_and_local_config_are_per_repository_snapshots() {
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli.clone());
        let root = repo(&cli, true).await;
        let child = repo(&cli, true).await;
        configure(&cli, root.path(), "Root", "root@example.test").await;
        configure(&cli, child.path(), "Child", "child@example.test").await;
        git(
            &cli,
            child.path(),
            &["config", "--local", "committer.name", "Child Committer"],
        )
        .await;
        let work = runtime.version_work(before_confirmation());
        work.admit([root.path().into(), child.path().into()])
            .await
            .unwrap();
        configure(&cli, root.path(), "Next", "next@example.test").await;
        work.scope(async {
            write(root.path(), "a.md", "a");
            write(child.path(), "b.md", "b");
            ops::commit_exact_path(&cli, root.path(), "a.md", "root")
                .await
                .unwrap();
            ops::commit_exact_path(&cli, child.path(), "b.md", "child")
                .await
                .unwrap();
            assert_eq!(
                author(&cli, root.path()).await,
                "Root|root@example.test|Root|root@example.test"
            );
            assert_eq!(
                author(&cli, child.path()).await,
                "Child|child@example.test|Child Committer|child@example.test"
            );
            assert!(
                tokio::spawn(async { VersionWork::current().is_none() })
                    .await
                    .unwrap()
            );
        })
        .await;
        drop(work);
        let local = runtime.version_work(AuthorSource::GitConfig);
        local
            .scope(async {
                write(root.path(), "next.md", "new work");
                ops::commit_exact_path(&cli, root.path(), "next.md", "next")
                    .await
                    .unwrap();
                assert_eq!(
                    author(&cli, root.path()).await,
                    "Next|next@example.test|Next|next@example.test"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn incompatible_work_is_refused_before_mutation_matching_profiles_share_and_clones_do_not_block()
     {
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli);
        let root = repo(runtime.cli().unwrap(), true).await;
        let child = repo(runtime.cli().unwrap(), true).await;
        let unrelated = repo(runtime.cli().unwrap(), true).await;
        let first = runtime.version_work(profile("Person", "first@example.test"));
        first.admit([root.path().into()]).await.unwrap();
        let same = runtime.version_work(profile("Person", "first@example.test"));
        // Distinct revision and participant id, same resulting author and committer.
        std::fs::create_dir(root.path().join("inline")).unwrap();
        same.admit([root.path().join("."), root.path().join("inline")])
            .await
            .unwrap();
        let retained = first.clone();
        drop(first);
        drop(same);

        let newer = runtime.version_work(profile("Person", "next@example.test"));
        let marker = root.path().join("not-created.md");
        let error = newer
            .scope(write_guard::scope(
                BTreeSet::from([root.path().to_path_buf(), unrelated.path().to_path_buf()]),
                std::slice::from_ref(&marker),
                async {
                    std::fs::write(&marker, "must not run")?;
                    Ok::<_, GitError>(())
                },
                |error| error,
            ))
            .await
            .unwrap_err();
        assert!(matches!(error, GitError::VersionAuthorConflict));
        assert!(!marker.exists());

        // No reservation from a rejected set, and independent repositories proceed.
        let independent = runtime.version_work(profile("Other", "other@example.test"));
        independent.admit([unrelated.path().into()]).await.unwrap();
        newer.admit([child.path().into()]).await.unwrap();

        drop(retained);
        newer.admit([root.path().into()]).await.unwrap();
    }

    #[tokio::test]
    async fn absent_host_identity_retains_commit_failure_and_noop_until_new_work() {
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli.clone());
        let project = repo(&cli, true).await;
        let path = project.path();
        configure(&cli, path, "", "").await;
        git(
            &cli,
            path,
            &["config", "--local", "user.useConfigOnly", "true"],
        )
        .await;
        let previous = runtime.version_work(before_confirmation());
        previous.admit([path.into()]).await.unwrap();
        previous
            .scope(async {
                assert!(
                    !ops::commit_exact_path(&cli, path, "baseline.md", "no-op")
                        .await
                        .unwrap()
                );
                assert!(
                    !versions::commit_single(
                        &cli,
                        path,
                        &["baseline.md".into()],
                        MessageLanguage::En
                    )
                    .await
                    .unwrap()
                );
                // Confirming a profile or editing host Git config cannot silently
                // substitute a different author for already admitted work.
                configure(&cli, path, "Ready", "ready@example.test").await;
                write(path, "unsaved.md", "content");
                let error = ops::commit_exact_path(&cli, path, "unsaved.md", "write")
                    .await
                    .unwrap_err();
                assert_eq!(
                    error.failure().unwrap().cause,
                    Some(GitFailureCause::Identity)
                );
                assert_eq!(
                    git(&cli, path, &["diff", "--cached", "--name-only"]).await,
                    ""
                );
            })
            .await;
        drop(previous);
        let work = runtime.version_work(profile("Participant", "participant@example.test"));
        work.scope(async {
            assert!(
                ops::commit_exact_path(&cli, path, "unsaved.md", "retry")
                    .await
                    .unwrap()
            );
            assert_eq!(author(&cli, path).await, PROFILE_AUTHOR);
        })
        .await;
    }

    fn content_on(repo: &Path) {
        crate::git::policy::write_user_policy(
            repo,
            &crate::git::policy::GitUserPolicy {
                auto_commit_content: true,
                ..Default::default()
            },
        )
        .unwrap();
    }

    async fn close(
        runtime: &GitRuntime,
        repo: &Path,
    ) -> Result<versions::auto::AutoVersions, GitError> {
        versions::auto::close(
            runtime,
            &TestHost::default(),
            repo,
            &versions::auto::Closing::all(std::time::Duration::ZERO),
            MessageLanguage::En,
        )
        .await
    }

    async fn path_author(cli: &GitCli, repo: &Path, path: &str) -> String {
        git(cli, repo, &["log", "-1", "--format=%ae|%ce", "--", path])
            .await
            .trim()
            .to_owned()
    }

    async fn registered_edit(
        runtime: &GitRuntime,
        work: &VersionWork,
        repo: &Path,
        path: &str,
        text: &str,
    ) {
        work.scope(async {
            work.admit_paths(&[repo.join(path)]).await.unwrap();
            write(repo, path, text);
            runtime.pending().record(repo, None, vec![repo.join(path)]);
        })
        .await;
    }

    #[tokio::test]
    async fn independent_groups_keep_their_accepted_profiles_and_watcher_uses_host_config() {
        let cli = cli();
        let mut runtime = GitRuntime::with_cli(cli.clone());
        runtime.activate_version_authority_for_tests();
        let repo = repo(&cli, true).await;
        let root = repo.path();
        content_on(root);
        let first = runtime.version_work(profile("Old", "old@example.test"));
        registered_edit(&runtime, &first, root, "a.md", "A").await;
        drop(first); // only retained pending work holds the admission
        let next = runtime.version_work(profile("New", "new@example.test"));
        registered_edit(&runtime, &next, root, "b.md", "B").await;
        drop(next);
        write(root, "z.md", "external");
        let closing = runtime.version_work(profile("Closing", "closing@example.test"));
        closing.scope(close(&runtime, root)).await.unwrap();
        assert_eq!(
            path_author(&cli, root, "a.md").await,
            "old@example.test|runtime@svode.invalid"
        );
        assert_eq!(
            path_author(&cli, root, "b.md").await,
            "new@example.test|runtime@svode.invalid"
        );
        assert_eq!(
            path_author(&cli, root, "z.md").await,
            "test@example.test|test@example.test"
        );
        assert!(runtime.pending().peek_under(root).is_empty());
    }

    #[tokio::test]
    async fn pending_mailmap_identity_rename_does_not_claim_independent_exact_writers() {
        use crate::git::access::RepositoryAccessState;
        use crate::git::autocommit::ExactPathPersistenceOutcome;

        let cli = cli();
        let runtime = Arc::new(GitRuntime::with_cli(cli.clone()));
        let project = repo(&cli, true).await;
        let root = project.path();
        let store = tempfile::tempdir().unwrap();
        let store_path = store.path().join("access.json");
        let access = RepositoryAccessState::new();
        let autocommit = AutocommitService::new(runtime.clone(), Arc::new(TestHost::default()));
        crate::git::policy::write_user_policy(
            root,
            &crate::git::policy::GitUserPolicy {
                auto_commit_system: false,
                ..Default::default()
            },
        )
        .unwrap();

        configure(&cli, root, "Old host", "old@example.test").await;
        let old = runtime.version_work(AuthorSource::GitConfig);
        old.scope(async {
            // The actor owner plans this exact path, then authorizes access
            // and changes current Git identity plus the portable mailmap.
            let plan = autocommit
                .plan_guarded_system_exact_path(&cli, root, ".mailmap")
                .await
                .unwrap();
            access
                .require_mutation(&cli, root, &store_path)
                .await
                .unwrap();
            configure(&cli, root, "New host", "new@example.test").await;
            write(
                root,
                ".mailmap",
                "New host <new@example.test> Old host <old@example.test>\n",
            );
            assert!(matches!(
                autocommit
                    .finish_guarded_exact_path_commit(
                        &cli,
                        root,
                        root,
                        ".mailmap",
                        "Rename contributor",
                        plan,
                        true,
                    )
                    .await,
                ExactPathPersistenceOutcome::Pending { .. }
            ));
        })
        .await;
        drop(old);

        let catalog = ".svode/agent-actors.json";
        let next = runtime.version_work(AuthorSource::GitConfig);
        next.scope(async {
            let plan = autocommit
                .plan_guarded_system_exact_path(&cli, root, catalog)
                .await
                .unwrap();
            access
                .require_mutation(&cli, root, &store_path)
                .await
                .unwrap();
            write(root, catalog, "{\"actors\":[]}\n");
            assert!(matches!(
                autocommit
                    .finish_guarded_exact_path_commit(
                        &cli,
                        root,
                        root,
                        catalog,
                        "Agent Actors",
                        plan,
                        true,
                    )
                    .await,
                ExactPathPersistenceOutcome::Pending { .. }
            ));
        })
        .await;
        drop(next);

        let routine = ".routines/Daily.md";
        let routine_work = runtime.version_work(AuthorSource::GitConfig);
        registered_edit(&runtime, &routine_work, root, routine, "Routine body").await;
        drop(routine_work);

        // Other system companions share the mailmap's conservative group.
        let rejected = runtime.version_work(AuthorSource::GitConfig);
        rejected
            .scope(async {
                assert!(matches!(
                    autocommit
                        .plan_guarded_system_exact_path(&cli, root, ".gitignore")
                        .await,
                    Err(GitError::VersionAuthorConflict)
                ));
            })
            .await;
        drop(rejected);

        let closing = runtime.version_work(AuthorSource::GitConfig);
        closing
            .scope(async {
                assert_eq!(
                    autocommit
                        .commit_exact_path_manual(&cli, root, root, catalog, "Save catalog")
                        .await,
                    ExactPathPersistenceOutcome::Committed
                );
                assert_eq!(
                    path_author(&cli, root, catalog).await,
                    "new@example.test|new@example.test"
                );
                assert_eq!(
                    autocommit
                        .commit_exact_path_manual(&cli, root, root, ".mailmap", "Save mailmap")
                        .await,
                    ExactPathPersistenceOutcome::Committed
                );
                assert_eq!(
                    path_author(&cli, root, ".mailmap").await,
                    "old@example.test|old@example.test"
                );
                assert_eq!(
                    autocommit
                        .commit_exact_path_manual(&cli, root, root, routine, "Save Routine")
                        .await,
                    ExactPathPersistenceOutcome::Committed
                );
                assert_eq!(
                    path_author(&cli, root, routine).await,
                    "new@example.test|new@example.test"
                );
            })
            .await;
        assert!(runtime.pending().peek_under(root).is_empty());
        assert_eq!(
            git(&cli, root, &["config", "--local", "user.email"])
                .await
                .trim(),
            "new@example.test"
        );
    }

    #[tokio::test]
    async fn manual_exact_child_save_retains_accepted_author_for_deferred_pointer() {
        use crate::git::autocommit::ExactPathPersistenceOutcome;

        let cli = cli();
        let runtime = Arc::new(GitRuntime::with_cli(cli.clone()));
        let project = repo(&cli, true).await;
        let source = repo(&cli, true).await;
        let root = project.path();
        git(
            &cli,
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.path().to_str().unwrap(),
                "child",
            ],
        )
        .await;
        git(&cli, root, &["commit", "-m", "Register child"]).await;
        let child = root.join("child");
        configure(&cli, &child, "Child host", "child-host@example.test").await;
        crate::git::policy::write_user_policy(
            &child,
            &crate::git::policy::GitUserPolicy {
                auto_commit_system: false,
                ..Default::default()
            },
        )
        .unwrap();
        let autocommit = AutocommitService::new(runtime.clone(), Arc::new(TestHost::default()));
        let original = runtime.version_work(profile("Original", "original@example.test"));
        original
            .scope(async {
                let plan = autocommit
                    .plan_guarded_system_exact_path(&cli, &child, ".mailmap")
                    .await
                    .unwrap();
                write(
                    &child,
                    ".mailmap",
                    "Contributor <contributor@example.test>\n",
                );
                assert!(matches!(
                    autocommit
                        .finish_guarded_exact_path_commit(
                            &cli,
                            &child,
                            &child,
                            ".mailmap",
                            "Contributor",
                            plan,
                            true,
                        )
                        .await,
                    ExactPathPersistenceOutcome::Pending { .. }
                ));
            })
            .await;
        drop(original);

        let newer = runtime.version_work(profile("Newer", "newer@example.test"));
        newer
            .scope(async {
                assert_eq!(
                    autocommit
                        .commit_exact_path_manual(&cli, &child, &child, ".mailmap", "Save child")
                        .await,
                    ExactPathPersistenceOutcome::Committed
                );
            })
            .await;
        drop(newer);
        assert_eq!(
            path_author(&cli, &child, ".mailmap").await,
            "original@example.test|runtime@svode.invalid"
        );
        let pending = runtime.pending().peek_under(root);
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].paths,
            vec![root.canonicalize().unwrap().join("child")]
        );
        assert!(pending[0].work.is_some());
        drop(pending);

        write(root, "unrelated.md", "staged, not selected");
        git(&cli, root, &["add", "--", "unrelated.md"]).await;
        let closing = runtime.version_work(profile("Another", "another@example.test"));
        closing
            .scope(async {
                assert_eq!(
                    autocommit
                        .commit_exact_path_manual(&cli, &child, root, "child", "Save pointer")
                        .await,
                    ExactPathPersistenceOutcome::Committed
                );
            })
            .await;
        assert_eq!(
            author(&cli, root).await,
            "Original|original@example.test|Svode|runtime@svode.invalid"
        );
        assert_eq!(
            git(&cli, root, &["diff", "--cached", "--name-only"])
                .await
                .trim(),
            "unrelated.md"
        );
        assert!(runtime.pending().peek_under(root).is_empty());
    }

    #[tokio::test]
    async fn admission_compares_shared_owner_paths_and_denies_incompatible_work_before_mutation() {
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli.clone());
        let repo = repo(&cli, true).await;
        let root = repo.path();
        write(root, "Tasks/schema.yaml", "columns: []");
        write(root, "Tasks/a.md", "A");
        write(root, "Tasks/b.md", "B");
        let first = runtime.version_work(profile("Old", "old@example.test"));
        first
            .admit_paths(&[
                root.join("Tasks/a.md"),
                root.join("Notes/old.md"),
                root.join(".svode/order.json"),
            ])
            .await
            .unwrap();
        let next = runtime.version_work(profile("New", "new@example.test"));
        for path in ["Tasks/b.md", "Notes", "Notes/old.md", ".svode/order.json"] {
            assert!(
                matches!(
                    next.admit_paths(&[root.join(path)]).await,
                    Err(GitError::VersionAuthorConflict)
                ),
                "{path}"
            );
        }
        next.admit_paths(&[root.join("Other.md")]).await.unwrap();
        let matching = runtime.version_work(profile("Old", "old@example.test"));
        matching
            .admit_paths(&[root.join("Tasks/b.md"), root.join(".svode/order.json")])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn explicit_close_uses_registered_work_not_new_caller() {
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli.clone());
        let repo = repo(&cli, true).await;
        let root = repo.path();
        let first = runtime.version_work(profile("Old", "old@example.test"));
        registered_edit(&runtime, &first, root, "a.md", "A").await;
        drop(first);
        write(root, "b.md", "B");
        let closing = runtime.version_work(profile("New", "new@example.test"));
        closing
            .scope(save::save(
                &runtime,
                &TestHost::default(),
                None,
                root,
                None,
                MessageLanguage::En,
            ))
            .await
            .unwrap();
        assert_eq!(
            path_author(&cli, root, "a.md").await,
            "old@example.test|runtime@svode.invalid"
        );
        assert_eq!(
            path_author(&cli, root, "b.md").await,
            "new@example.test|runtime@svode.invalid"
        );
        assert!(runtime.pending().peek_under(root).is_empty());
    }

    #[tokio::test]
    async fn retained_creation_rename_and_import_close_with_original_author() {
        use crate::git::pending::{Relocation, StructuralChange, StructuralOp};
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli.clone());
        let repo = repo(&cli, true).await;
        let root = repo.path();
        content_on(root);
        let old = runtime.version_work(profile("Old", "old@example.test"));
        old.scope(async {
            let draft = root.join("Draft.md");
            let final_path = root.join("Final.md");
            old.admit_paths(&[
                draft.clone(),
                final_path.clone(),
                root.join(".svode/order.json"),
                root.join("asset.bin"),
            ])
            .await
            .unwrap();
            write(root, "Draft.md", "content");
            write(root, ".svode/order.json", "{}");
            runtime.pending().record(
                root,
                Some(
                    StructuralChange::new(StructuralOp::Create("Draft".into()))
                        .creating(draft.clone()),
                ),
                vec![draft.clone(), root.join(".svode/order.json")],
            );
            std::fs::rename(&draft, &final_path).unwrap();
            runtime.pending().record(
                root,
                Some(
                    StructuralChange::new(StructuralOp::Rename {
                        old: "Draft".into(),
                        new: "Final".into(),
                    })
                    .relocating(Relocation {
                        source: draft.clone(),
                        target: final_path.clone(),
                    }),
                ),
                vec![draft, final_path, root.join(".svode/order.json")],
            );
            write(root, "asset.bin", "Attachment");
            runtime.pending().record(
                root,
                Some(StructuralChange::new(StructuralOp::Create(
                    "Attachment".into(),
                ))),
                vec![root.join("asset.bin")],
            );
        })
        .await;
        drop(old);
        close(&runtime, root).await.unwrap();
        assert_eq!(
            path_author(&cli, root, "Final.md").await,
            "old@example.test|runtime@svode.invalid"
        );
        assert_eq!(
            path_author(&cli, root, "asset.bin").await,
            "old@example.test|runtime@svode.invalid"
        );
        assert!(runtime.pending().peek_under(root).is_empty());
    }

    #[tokio::test]
    async fn watcher_without_host_config_stops_and_recovers_as_host_not_participant() {
        let cli = cli();
        let mut runtime = GitRuntime::with_cli(cli.clone());
        runtime.activate_version_authority_for_tests();
        let repo = repo(&cli, true).await;
        let root = repo.path();
        content_on(root);
        configure(&cli, root, "", "").await;
        git(
            &cli,
            root,
            &["config", "--local", "user.useConfigOnly", "true"],
        )
        .await;
        let participant = runtime.version_work(profile("Participant", "participant@example.test"));
        registered_edit(&runtime, &participant, root, "a.md", "A").await;
        drop(participant);
        write(root, "z.md", "external");
        let error = close(&runtime, root).await.unwrap_err();
        assert_eq!(
            error.failure().unwrap().cause,
            Some(GitFailureCause::Identity)
        );
        assert_eq!(
            path_author(&cli, root, "a.md").await,
            "participant@example.test|runtime@svode.invalid"
        );
        assert!(root.join("z.md").exists());
        assert_eq!(path_author(&cli, root, "z.md").await, "");
        configure(&cli, root, "Host", "host@example.test").await;
        close(&runtime, root).await.unwrap();
        assert_eq!(
            path_author(&cli, root, "z.md").await,
            "host@example.test|host@example.test"
        );
    }

    #[tokio::test]
    async fn system_only_uses_registered_system_context_and_leaves_content_pending() {
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli.clone());
        let repo = repo(&cli, true).await;
        let root = repo.path();
        crate::git::policy::write_user_policy(
            root,
            &crate::git::policy::GitUserPolicy {
                auto_commit_system: true,
                ..Default::default()
            },
        )
        .unwrap();
        let content = runtime.version_work(profile("Content", "content@example.test"));
        registered_edit(&runtime, &content, root, "a.md", "A").await;
        drop(content);
        let system = runtime.version_work(profile("System", "system@example.test"));
        system
            .scope(async {
                system
                    .admit_paths(&[root.join(".gitignore")])
                    .await
                    .unwrap();
                write(root, ".gitignore", "example.tmp\n");
                runtime.record_pending_system(root, root, &[".gitignore".into()]);
            })
            .await;
        drop(system);
        close(&runtime, root).await.unwrap();
        assert_eq!(
            path_author(&cli, root, ".gitignore").await,
            "system@example.test|runtime@svode.invalid"
        );
        assert_eq!(path_author(&cli, root, "a.md").await, "");
        assert_eq!(runtime.pending().peek_under(root).len(), 1);
    }

    #[tokio::test]
    async fn a_reverted_registered_group_releases_only_clean_work() {
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli.clone());
        let repo = repo(&cli, true).await;
        let root = repo.path();
        content_on(root);
        let old = runtime.version_work(profile("Old", "old@example.test"));
        registered_edit(&runtime, &old, root, "baseline.md", "changed").await;
        drop(old);
        write(root, "baseline.md", "baseline\n");
        close(&runtime, root).await.unwrap();
        assert!(runtime.pending().peek_under(root).is_empty());
        let next = runtime.version_work(profile("New", "new@example.test"));
        next.admit_paths(&[root.join("baseline.md")]).await.unwrap();
    }

    #[tokio::test]
    async fn failed_group_retries_original_snapshot_and_releases_only_committed_work() {
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli.clone());
        let temp = repo(&cli, true).await;
        let root = temp.path();
        content_on(root);
        let old = runtime.version_work(profile("Old", "old@example.test"));
        registered_edit(&runtime, &old, root, "a.md", "A").await;
        drop(old);
        let hook = root.join(".git/hooks/pre-commit");
        #[cfg(unix)]
        svode_testkit::write_executable(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(windows)]
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        assert_eq!(
            close(&runtime, root)
                .await
                .unwrap_err()
                .failure()
                .unwrap()
                .cause,
            Some(GitFailureCause::Hook)
        );
        let newer = runtime.version_work(profile("New", "new@example.test"));
        assert!(matches!(
            newer.admit_paths(&[root.join("a.md")]).await,
            Err(GitError::VersionAuthorConflict)
        ));
        std::fs::remove_file(&hook).unwrap();
        newer.scope(close(&runtime, root)).await.unwrap();
        assert_eq!(
            path_author(&cli, root, "a.md").await,
            "old@example.test|runtime@svode.invalid"
        );
        newer.admit_paths(&[root.join("a.md")]).await.unwrap();
    }

    #[tokio::test]
    async fn deferred_space_creation_commit_retains_its_original_context() {
        use crate::project::space::{SpaceCreate, create};
        use crate::storage::config::SpaceGitType;
        let cli = cli();
        let runtime = GitRuntime::with_cli(cli.clone());
        let temp = repo(&cli, true).await;
        let root = temp.path();
        crate::project::scaffold::scaffold(
            root,
            "Project",
            "",
            "",
            crate::project::scaffold::Storage::Own,
        )
        .unwrap();
        git(&cli, root, &["add", "--all"]).await;
        git(&cli, root, &["commit", "-m", "Scaffold"]).await;
        content_on(root);
        let old = runtime.version_work(profile("Old", "old@example.test"));
        let host = TestHost::default();
        old.scope(create(
            &runtime,
            &host,
            SpaceCreate {
                project: root.to_owned(),
                name: "Child".into(),
                folder: "child".into(),
                git_type: SpaceGitType::Inline,
                icon: None,
                description: None,
            },
        ))
        .await
        .unwrap();
        drop(old);
        let closing = runtime.version_work(profile("New", "new@example.test"));
        closing
            .scope(crate::git::space_creation::commit_pending(
                &runtime, &host, root,
            ))
            .await
            .unwrap();
        assert_eq!(
            path_author(&cli, root, "child/README.md").await,
            "old@example.test|runtime@svode.invalid"
        );
        assert!(runtime.pending().peek_under(root).is_empty());
    }

    #[tokio::test]
    async fn exact_system_retry_does_not_substitute_the_closing_profile() {
        let cli = cli();
        let runtime = Arc::new(GitRuntime::with_cli(cli.clone()));
        let temp = repo(&cli, true).await;
        let root = temp.path();
        let service = AutocommitService::new(runtime.clone(), Arc::new(TestHost::default()));
        let old = runtime.version_work(profile("Old", "old@example.test"));
        old.scope(async {
            old.admit_paths(&[root.join(".gitignore")]).await.unwrap();
            write(root, ".gitignore", "abc\n");
            runtime.record_pending_system(root, root, &[".gitignore".into()]);
        })
        .await;
        drop(old);
        let current = runtime.version_work(profile("New", "new@example.test"));
        current
            .scope(service.commit_system_manual_now(
                root.to_owned(),
                root.to_owned(),
                SystemCommitKind::Gitignore,
            ))
            .await
            .unwrap();
        assert_eq!(
            path_author(&cli, root, ".gitignore").await,
            "old@example.test|runtime@svode.invalid"
        );
        assert!(runtime.pending().peek_under(root).is_empty());
    }
    #[tokio::test]
    async fn structural_deletion_versions_only_its_owned_paths() {
        let cli = cli();
        let runtime = Arc::new(GitRuntime::with_cli(cli.clone()));
        let project = repo(&cli, true).await;
        let root = project.path();
        write(root, "Space/removed.md", "Removed");
        write(root, "unrelated.md", "Before");
        git(&cli, root, &["add", "--all"]).await;
        git(&cli, root, &["commit", "-m", "Base"]).await;
        crate::git::policy::write_user_policy(
            root,
            &crate::git::policy::GitUserPolicy {
                auto_commit_structural: true,
                ..Default::default()
            },
        )
        .unwrap();
        write(root, "unrelated.md", "Keep staged");
        git(&cli, root, &["add", "unrelated.md"]).await;
        let work = runtime.version_work(profile("Participant", "participant@example.test"));
        let paths = vec![root.join("Space")];
        work.admit_paths(&paths).await.unwrap();
        std::fs::remove_dir_all(root.join("Space")).unwrap();
        let service = AutocommitService::new(runtime.clone(), Arc::new(TestHost::default()));
        work.scope(service.commit_structural_paths_now(root, paths, "Remove inline space"))
            .await
            .unwrap();
        assert_eq!(author(&cli, root).await, PROFILE_AUTHOR);
        assert_eq!(
            git(&cli, root, &["show", "--format=", "--name-only", "HEAD"])
                .await
                .trim(),
            "Space/removed.md"
        );
        assert_eq!(
            git(&cli, root, &["diff", "--cached", "--name-only"])
                .await
                .trim(),
            "unrelated.md"
        );
    }
}
