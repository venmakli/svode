use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use super::GitError;
use super::cli::GitCli;
use super::host::GitHost;
use super::ops;
use super::pending::PendingPaths;
pub use super::pending::{StructuralChange, StructuralOp};
use super::space_creation::{self, PendingCreation};
use super::state::GitRuntime;
use crate::storage::config::SpaceGitType;

const FLUSH_ALL_TIMEOUT_SECS: u64 = 10;

#[derive(Debug, Clone, Copy)]
enum CommitIntent {
    StructuralLifecycle,
    SystemConfig,
    ManualExplicit,
}

/// Categories of system-level auto-commits — messages and file scopes.
#[derive(Debug, Clone, Copy)]
pub enum SystemCommitKind {
    SpaceConfig,
    ReorderSpaces,
    Gitignore,
    AgentInstructions,
    AssetsStrategy,
}

impl SystemCommitKind {
    fn message(self) -> &'static str {
        match self {
            SystemCommitKind::SpaceConfig => "Update space config",
            SystemCommitKind::ReorderSpaces => "Reorder spaces",
            SystemCommitKind::Gitignore => "Update .gitignore",
            SystemCommitKind::AgentInstructions => "Update agent instructions",
            SystemCommitKind::AssetsStrategy => "Update assets strategy",
        }
    }

    /// Paths to stage, relative to the space root.
    pub fn paths(self) -> &'static [&'static str] {
        match self {
            SystemCommitKind::SpaceConfig => &[".svode/config.json"],
            SystemCommitKind::ReorderSpaces => &[".svode/config.json"],
            SystemCommitKind::Gitignore => &[".gitignore"],
            SystemCommitKind::AgentInstructions => &[".svode/AGENTS.md"],
            SystemCommitKind::AssetsStrategy => &[
                ".gitattributes",
                ".gitignore",
                ".lfsconfig",
                ".svode/config.json",
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExactPathPendingReason {
    PolicyOff,
    TargetDirty,
    IndexStaged,
    TargetChanged,
    IndexInterference,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ExactPathPersistenceOutcome {
    Committed,
    Pending { reason: ExactPathPendingReason },
    Failed { message: String },
    Clean,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardedExactPathPlan {
    Eligible,
    Pending(ExactPathPendingReason),
}

/// Managed Git history of Svode's own structural, system and scaffold
/// changes. Policy admission, staging, the commit and the parent pointer
/// belong here; the host only authorizes the repository and delivers the
/// resulting notifications.
pub struct AutocommitService {
    runtime: Arc<GitRuntime>,
    host: Arc<dyn GitHost>,
    pending: Arc<PendingPaths>,
}

impl AutocommitService {
    pub fn new(runtime: Arc<GitRuntime>, host: Arc<dyn GitHost>) -> Self {
        let pending = runtime.pending();
        Self {
            runtime,
            host,
            pending,
        }
    }

    /// Register path-scoped content/workspace changes for the next commit:
    /// an explicit one, or an automatic version when content commits are on
    /// (Stage 11 1.E). No commit is created here.
    ///
    /// The op is pushed into `pending` synchronously, before returning — this
    /// way any commit invoked afterwards sees the effect immediately.
    pub fn schedule_structural_paths(
        &self,
        _project_path: PathBuf,
        space_path: PathBuf,
        change: StructuralChange,
        paths: Vec<PathBuf>,
    ) {
        self.pending.record(&space_path, Some(change), paths);
        self.host.content_recorded(&space_path);
    }
}

impl AutocommitService {
    /// Commit a system-level change (config / AI settings / CLI integration)
    /// immediately. Runs inline with the caller so any subsequent IPC call
    /// sees the commit already landed.
    pub async fn commit_system_now(
        &self,
        project_path: PathBuf,
        space_path: PathBuf,
        kind: SystemCommitKind,
    ) -> Result<(), GitError> {
        if !space_path.exists() {
            tracing::warn!(
                "commit_system_now: space path missing, skipping: {}",
                space_path.display()
            );
            return Ok(());
        }

        let cli = self.runtime.require_cli()?;
        let git_type = ops::detect_space_git_type(&cli, &project_path, &space_path).await?;
        let policy_path = policy_path_for_git_type(&project_path, &space_path, git_type);
        if !background_commit_allowed(policy_path, CommitIntent::SystemConfig) {
            self.retain_system_scope(&cli, &project_path, &space_path, git_type, kind)
                .await;
            return Ok(());
        }

        let result = do_commit_system(
            &self.runtime,
            self.host.as_ref(),
            &project_path,
            &space_path,
            git_type,
            kind,
            CommitIntent::SystemConfig,
        )
        .await;
        self.retain_system_scope(&cli, &project_path, &space_path, git_type, kind)
            .await;
        result
    }

    /// Commit a system-level change from an explicit user save path. Manual
    /// entrypoints are intentionally not gated by background autocommit flags.
    pub async fn commit_system_manual_now(
        &self,
        project_path: PathBuf,
        space_path: PathBuf,
        kind: SystemCommitKind,
    ) -> Result<(), GitError> {
        if !space_path.exists() {
            return Ok(());
        }

        let cli = self.runtime.require_cli()?;
        let git_type = ops::detect_space_git_type(&cli, &project_path, &space_path).await?;

        if !background_commit_allowed(&space_path, CommitIntent::ManualExplicit) {
            return Ok(());
        }

        let repo = policy_path_for_git_type(&project_path, &space_path, git_type);
        let paths = kind
            .paths()
            .iter()
            .map(|path| {
                super::path::repo_relative_from_base(
                    repo,
                    &space_path.join(path),
                    super::path::RootMode::Reject,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let work = self.pending.work_for_paths(repo, &paths).await?;
        let commit = async {
            self.host.authorize_repository(repo).await?;
            do_commit_system(
                &self.runtime,
                self.host.as_ref(),
                &project_path,
                &space_path,
                git_type,
                kind,
                CommitIntent::ManualExplicit,
            )
            .await
        };
        let result = match work {
            Some(work) => work.scope(commit).await,
            None => commit.await,
        };
        let before = self.pending.watermark();
        if let Ok(status) = ops::full_status(&cli, repo).await {
            self.pending.settle_clean(
                repo,
                &status
                    .files
                    .into_iter()
                    .map(|file| file.path)
                    .collect::<Vec<_>>(),
                before,
            );
        }
        result
    }

    async fn retain_system_scope(
        &self,
        cli: &GitCli,
        project: &Path,
        space: &Path,
        git_type: SpaceGitType,
        kind: SystemCommitKind,
    ) {
        if super::version_context::VersionWork::current().is_none() {
            return;
        }
        let repo = policy_path_for_git_type(project, space, git_type);
        let requested = kind
            .paths()
            .iter()
            .filter_map(|path| {
                super::path::repo_relative_from_base(
                    repo,
                    &space.join(path),
                    super::path::RootMode::Reject,
                )
                .ok()
            })
            .collect::<Vec<_>>();
        let dirty = ops::full_status(cli, repo).await.ok();
        let paths = requested
            .into_iter()
            .filter(|path| {
                dirty
                    .as_ref()
                    .is_none_or(|status| status.files.iter().any(|file| file.path == *path))
            })
            .collect::<Vec<_>>();
        self.runtime.record_pending_system(space, repo, &paths);
    }

    /// Capture background exact-path eligibility before the owning mutation.
    /// The caller must hold the effective repository's `GitState` lock across
    /// this preflight, the mutation, and `finish_guarded_exact_path_commit`.
    pub async fn plan_guarded_system_exact_path(
        &self,
        cli: &GitCli,
        repo: &Path,
        path: &str,
    ) -> Result<GuardedExactPathPlan, GitError> {
        plan_guarded_system_exact_path(cli, repo, path).await
    }

    /// Capture background eligibility for an exact-path structural commit in
    /// the root repository. A newly registered local submodule with clean,
    /// tracked metadata is the one safe exception to the usual clean-target
    /// requirement: before its first child commit the root necessarily reports
    /// that direct child as untracked.
    pub async fn plan_guarded_structural_exact_path(
        &self,
        cli: &GitCli,
        repo: &Path,
        path: &str,
        allow_registered_unborn_submodule: bool,
    ) -> Result<GuardedExactPathPlan, GitError> {
        plan_guarded_structural_exact_path(cli, repo, path, allow_registered_unborn_submodule).await
    }

    /// Complete a previously planned background exact-path commit.
    /// `target_matches_expected` is supplied by the artifact owner after it
    /// re-reads and validates the just-published result.
    pub async fn finish_guarded_exact_path_commit(
        &self,
        cli: &GitCli,
        space_path: &Path,
        repo: &Path,
        path: &str,
        message: &str,
        plan: GuardedExactPathPlan,
        target_matches_expected: bool,
    ) -> ExactPathPersistenceOutcome {
        let parent = if plan == GuardedExactPathPlan::Eligible && target_matches_expected {
            match exact_commit_parent(cli, repo).await {
                Ok(parent) => parent,
                Err(error) => {
                    self.runtime
                        .record_pending_system(space_path, repo, &[path.to_owned()]);
                    return ExactPathPersistenceOutcome::Failed {
                        message: error.to_string(),
                    };
                }
            }
        } else {
            None
        };
        super::local_repair::repair_locked_best_effort(self.host.as_ref(), cli, repo).await;
        let outcome =
            finish_guarded_exact_path(cli, repo, path, message, plan, target_matches_expected)
                .await;
        if outcome == ExactPathPersistenceOutcome::Committed {
            self.publish_exact_commit(space_path, repo, parent);
        } else if target_matches_expected && outcome != ExactPathPersistenceOutcome::Clean {
            self.runtime
                .record_pending_system(space_path, repo, &[path.to_owned()]);
        }
        self.settle_exact_clean(cli, repo, &outcome).await;
        outcome
    }

    /// Manual exact-path save. Background policy is intentionally ignored;
    /// consent and stale-review validation belong to the artifact owner.
    pub async fn commit_exact_path_manual(
        &self,
        cli: &GitCli,
        space_path: &Path,
        repo: &Path,
        path: &str,
        message: &str,
    ) -> ExactPathPersistenceOutcome {
        let work = match self.pending.work_for_paths(repo, &[path.to_owned()]).await {
            Ok(work) => work,
            Err(error) => {
                return ExactPathPersistenceOutcome::Failed {
                    message: error.to_string(),
                };
            }
        };
        let commit = self.commit_exact_path_with_effects(cli, space_path, repo, path, message);
        let outcome = match work {
            Some(work) => work.scope(commit).await,
            None => commit.await,
        };
        self.settle_exact_clean(cli, repo, &outcome).await;
        outcome
    }

    async fn settle_exact_clean(
        &self,
        cli: &GitCli,
        repo: &Path,
        outcome: &ExactPathPersistenceOutcome,
    ) {
        let before = self.pending.watermark();
        if matches!(
            outcome,
            ExactPathPersistenceOutcome::Committed | ExactPathPersistenceOutcome::Clean
        ) && let Ok(status) = ops::full_status(cli, repo).await
        {
            self.pending.settle_clean(
                repo,
                &status
                    .files
                    .into_iter()
                    .map(|file| file.path)
                    .collect::<Vec<_>>(),
                before,
            );
        }
    }

    async fn commit_exact_path_with_effects(
        &self,
        cli: &GitCli,
        space_path: &Path,
        repo: &Path,
        path: &str,
        message: &str,
    ) -> ExactPathPersistenceOutcome {
        let parent = match exact_commit_parent(cli, repo).await {
            Ok(parent) => parent,
            Err(error) => {
                return ExactPathPersistenceOutcome::Failed {
                    message: error.to_string(),
                };
            }
        };
        super::local_repair::repair_locked_best_effort(self.host.as_ref(), cli, repo).await;
        let outcome = exact_path_outcome(cli, repo, path, message).await;
        if outcome == ExactPathPersistenceOutcome::Committed {
            self.publish_exact_commit(space_path, repo, parent);
        }
        outcome
    }

    fn publish_exact_commit(&self, space: &Path, repo: &Path, parent: Option<(PathBuf, String)>) {
        // Transfer authority to the derived Gitlink before the child's clean
        // registration is retired, even when the root follow-up is deferred.
        if let Some((parent, path)) = parent {
            self.runtime
                .record_pending_system(&parent, &parent, &[path]);
        }
        self.host.publish_commit(space, repo);
        schedule_auto_sync(self.host.as_ref(), repo);
    }

    /// Persist a structural deletion's own paths, not the entire dirty
    /// repository. Missing paths are included only if recorded by Git.
    /// If policy or an existing creation holds the paths, they retain the
    /// accepted work for an explicit save or the usual group closing.
    pub async fn commit_structural_paths_now(
        &self,
        space: &Path,
        paths: Vec<PathBuf>,
        message: &str,
    ) -> Result<(), GitError> {
        let cli = self.runtime.require_cli()?;
        let repo = super::access::resolve_repository(&cli, space).await?;
        let paths = paths
            .iter()
            .map(|path| {
                let path = super::version_context::physical_path(path)?;
                super::path::repo_relative_from_base(&repo, &path, super::path::RootMode::Reject)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let lock = self.runtime.get_lock(&repo).await;
        let _guard = lock.lock().await;
        let _writes =
            super::write_guard::acquire(&std::collections::BTreeSet::from([repo.clone()]), &[])
                .await?;
        self.runtime.record_pending_system(space, &repo, &paths);
        let before = self.pending.watermark();
        let result = commit_prepared_paths(
            &self.runtime,
            &cli,
            self.host.as_ref(),
            &repo,
            &paths,
            message,
            CommitIntent::StructuralLifecycle,
            true,
        )
        .await;
        if let Ok(status) = ops::full_status(&cli, &repo).await {
            self.pending.settle_clean(
                &repo,
                &status
                    .files
                    .into_iter()
                    .map(|file| file.path)
                    .collect::<Vec<_>>(),
                before,
            );
        }
        let immediate = result?;
        if immediate.created {
            self.host.publish_commit(space, &repo);
            schedule_auto_sync(self.host.as_ref(), &repo);
        }
        immediate.refusal()
    }

    /// Register an explicit touched-path set of a schema or `unique_id`
    /// mutation (`schema.yaml`, its `next` and the items it rewrote) as
    /// content changes. Schemas and items are content: the set stays
    /// pending until a manual commit, or an automatic content version when
    /// content commits are enabled. Nothing is committed here and the message
    /// is unused.
    pub async fn commit_paths_now(
        &self,
        _project_path: PathBuf,
        space_path: PathBuf,
        paths: Vec<PathBuf>,
        _message: String,
    ) -> Result<(), GitError> {
        if paths.is_empty() || !space_path.exists() {
            return Ok(());
        }

        self.pending.record(&space_path, None, paths);
        self.host.content_recorded(&space_path);
        Ok(())
    }

    /// A successful ordinary Page write is already a known managed edit.
    /// Retain its authority without adding a structural operation or
    /// changing the existing Page/Fields group classification.
    pub fn record_managed_paths(&self, project: Option<&str>, space: &str, paths: &[PathBuf]) {
        if super::version_context::VersionWork::current().is_none() || paths.is_empty() {
            return;
        }
        for (owner, paths) in crate::structure::grouped_abs_paths_by_space(project, space, paths) {
            self.pending.record(&owner, None, paths);
            // The existing watcher schedules the pause; this only records
            // provenance, not an operation that must close immediately.
        }
    }

    /// Make the pending creation commits of the Spaces of `project_path`
    /// where structural commits are on for it (Stage 11 05 «Коммиты
    /// создания»): only their creation paths, one commit per Space.
    pub async fn commit_space_creations(&self, project_path: &Path) -> Result<usize, GitError> {
        super::space_creation::commit_pending(&self.runtime, self.host.as_ref(), project_path).await
    }

    /// Commit the scaffolded `.svode/` directory.
    pub async fn commit_scaffold(
        &self,
        project_path: PathBuf,
        space_path: PathBuf,
    ) -> Result<(), GitError> {
        do_commit_scaffold(
            &self.runtime,
            self.host.as_ref(),
            &project_path,
            &space_path,
            false,
        )
        .await
    }

    /// Commit the scaffolded `.svode/` directory plus a newly-created README.
    pub async fn commit_scaffold_with_readme(
        &self,
        project_path: PathBuf,
        space_path: PathBuf,
    ) -> Result<(), GitError> {
        do_commit_scaffold(
            &self.runtime,
            self.host.as_ref(),
            &project_path,
            &space_path,
            true,
        )
        .await
    }

    /// Commit a newly-created scope home README without staging existing scaffold files.
    pub async fn commit_scope_readme(
        &self,
        project_path: PathBuf,
        space_path: PathBuf,
    ) -> Result<(), GitError> {
        if !space_path.exists() {
            return Ok(());
        }

        let cli = self.runtime.require_cli()?;
        let git_type = ops::detect_space_git_type(&cli, &project_path, &space_path).await?;
        let policy_path = policy_path_for_git_type(&project_path, &space_path, git_type);
        if !background_commit_allowed(policy_path, CommitIntent::StructuralLifecycle) {
            return Ok(());
        }

        do_commit_paths(
            &self.runtime,
            self.host.as_ref(),
            &project_path,
            &space_path,
            git_type,
            vec![space_path.join("README.md")],
            "Scaffold README",
        )
        .await
    }

    /// Flush all pending timers on shutdown. Wrapped in a timeout so a hung
    /// network or lock doesn't prevent process exit.
    pub async fn flush_all(&self) {
        let fut = async {
            self.pending.clear();
        };

        if let Err(_) = tokio::time::timeout(Duration::from_secs(FLUSH_ALL_TIMEOUT_SECS), fut).await
        {
            tracing::warn!(
                "flush_all: timeout after {}s, pending commits dropped",
                FLUSH_ALL_TIMEOUT_SECS
            );
        }
    }
}

async fn exact_commit_parent(
    cli: &GitCli,
    repo: &Path,
) -> Result<Option<(PathBuf, String)>, GitError> {
    if super::version_context::VersionWork::current().is_none() {
        return Ok(None);
    }
    let repo = super::access::local_repository_root(repo)?;
    let Some(parent) = super::branch::parent(cli, &repo)
        .await?
        .filter(|parent| super::version_context::project_contains(parent))
    else {
        return Ok(None);
    };
    let path = super::path::repo_relative_from_base(&parent, &repo, super::path::RootMode::Reject)?;
    Ok(Some((parent, path)))
}

pub async fn plan_guarded_system_exact_path(
    cli: &GitCli,
    repo: &Path,
    path: &str,
) -> Result<GuardedExactPathPlan, GitError> {
    super::version_context::admit_version_paths(repo, &[path.to_owned()]).await?;
    if !background_commit_allowed(repo, CommitIntent::SystemConfig) {
        return Ok(classify_guarded_exact_path_preflight(false, false, false));
    }
    if ops::exact_path_has_changes(cli, repo, path).await? {
        return Ok(classify_guarded_exact_path_preflight(true, true, false));
    }
    Ok(classify_guarded_exact_path_preflight(
        true,
        false,
        ops::has_staged_changes(cli, repo).await?,
    ))
}
pub async fn plan_guarded_structural_exact_path(
    cli: &GitCli,
    repo: &Path,
    path: &str,
    allow_registered_unborn_submodule: bool,
) -> Result<GuardedExactPathPlan, GitError> {
    super::version_context::admit_version_paths(repo, &[path.to_owned()]).await?;
    if !background_commit_allowed(repo, CommitIntent::StructuralLifecycle) {
        return Ok(classify_guarded_exact_path_preflight(false, false, false));
    }
    let mut target_dirty = ops::exact_path_has_changes(cli, repo, path).await?;
    if target_dirty
        && allow_registered_unborn_submodule
        && ops::is_registered_unborn_submodule_target(cli, repo, path).await?
    {
        target_dirty = false;
    }
    if target_dirty {
        return Ok(classify_guarded_exact_path_preflight(true, true, false));
    }
    Ok(classify_guarded_exact_path_preflight(
        true,
        false,
        ops::has_staged_changes(cli, repo).await?,
    ))
}
pub struct ExactPathCommitResult {
    pub outcome: ExactPathPersistenceOutcome,
    pub oid: Option<String>,
}
impl From<ExactPathPersistenceOutcome> for ExactPathCommitResult {
    fn from(outcome: ExactPathPersistenceOutcome) -> Self {
        Self { outcome, oid: None }
    }
}
pub async fn finish_guarded_exact_path(
    cli: &GitCli,
    repo: &Path,
    path: &str,
    message: &str,
    plan: GuardedExactPathPlan,
    target_matches_expected: bool,
) -> ExactPathPersistenceOutcome {
    finish_guarded_exact_path_receipt(cli, repo, path, message, plan, target_matches_expected)
        .await
        .outcome
}
pub async fn finish_guarded_exact_path_receipt(
    cli: &GitCli,
    repo: &Path,
    path: &str,
    message: &str,
    plan: GuardedExactPathPlan,
    target_matches_expected: bool,
) -> ExactPathCommitResult {
    if let GuardedExactPathPlan::Pending(reason) = plan {
        return ExactPathPersistenceOutcome::Pending { reason }.into();
    }
    if !target_matches_expected {
        return ExactPathPersistenceOutcome::Pending {
            reason: ExactPathPendingReason::TargetChanged,
        }
        .into();
    }
    match ops::has_staged_changes(cli, repo).await {
        Ok(true) => {
            return ExactPathPersistenceOutcome::Pending {
                reason: ExactPathPendingReason::IndexInterference,
            }
            .into();
        }
        Ok(false) => {}
        Err(error) => {
            return ExactPathPersistenceOutcome::Failed {
                message: error.to_string(),
            }
            .into();
        }
    }
    exact_path_receipt(cli, repo, path, message).await
}
async fn exact_path_receipt(
    cli: &GitCli,
    repo: &Path,
    path: &str,
    message: &str,
) -> ExactPathCommitResult {
    match ops::commit_exact_path_receipt(cli, repo, path, message).await {
        Ok(Some(receipt)) => ExactPathCommitResult {
            outcome: ExactPathPersistenceOutcome::Committed,
            oid: receipt.oid,
        },
        Ok(None) => ExactPathPersistenceOutcome::Clean.into(),
        Err(error) => ExactPathPersistenceOutcome::Failed {
            message: error.to_string(),
        }
        .into(),
    }
}
async fn exact_path_outcome(
    cli: &GitCli,
    repo: &Path,
    path: &str,
    message: &str,
) -> ExactPathPersistenceOutcome {
    exact_path_receipt(cli, repo, path, message).await.outcome
}
fn classify_guarded_exact_path_preflight(
    policy_enabled: bool,
    target_dirty: bool,
    index_staged: bool,
) -> GuardedExactPathPlan {
    if !policy_enabled {
        GuardedExactPathPlan::Pending(ExactPathPendingReason::PolicyOff)
    } else if target_dirty {
        GuardedExactPathPlan::Pending(ExactPathPendingReason::TargetDirty)
    } else if index_staged {
        GuardedExactPathPlan::Pending(ExactPathPendingReason::IndexStaged)
    } else {
        GuardedExactPathPlan::Eligible
    }
}

/// What an immediate commit of an operation made: whether its own commit
/// landed, and the refusal of the creation commits it made first, which
/// leaves their paths, and the operation's paths among them, uncommitted.
struct Immediate {
    created: bool,
    creation: Option<GitError>,
}

impl Immediate {
    /// The refusal of the creation commits, once the operation's own commit
    /// was delivered.
    fn refusal(self) -> Result<(), GitError> {
        self.creation.map_or(Ok(()), Err)
    }
}

async fn commit_prepared_paths(
    runtime: &GitRuntime,
    cli: &GitCli,
    host: &dyn GitHost,
    repo: &Path,
    paths: &[String],
    message: &str,
    intent: CommitIntent,
    optional: bool,
) -> Result<Immediate, GitError> {
    if !background_commit_allowed(repo, intent) {
        return Ok(Immediate {
            created: false,
            creation: None,
        });
    }
    let missing = |path: &String| optional && !repo.join(path).exists();
    let mut scopes = Vec::new();
    if paths.iter().any(missing) {
        // A missing optional path stays in scope while the index or a staged
        // deletion still records something at or under it.
        let indexed =
            super::staging::read_paths(cli, repo, &["ls-files", "--cached", "-z"]).await?;
        let staged = super::staging::read_paths(
            cli,
            repo,
            &["diff", "--cached", "--name-only", "-z", "--no-renames"],
        )
        .await?;
        for path in paths {
            if !missing(path)
                || super::staging::under(&indexed, path).next().is_some()
                || super::staging::under(&staged, path).next().is_some()
            {
                scopes.push(path.clone());
            }
        }
    } else {
        scopes.extend_from_slice(paths);
    }
    let (scopes, creation) = after_pending_creations(runtime, cli, host, repo, scopes).await?;
    // Only the operation's own paths: other staged changes stay staged.
    let created = super::versions::commit_exact(cli, repo, &scopes, message).await?;
    Ok(Immediate { created, creation })
}

/// The scopes of an immediate commit once the Spaces of `repo` whose
/// `SpaceRef` is not committed yet are taken care of (DF-323 R3, Stage 11
/// 05 «Коммиты создания» n. 4): where the scopes take a path of such a
/// creation, its creation commits come first where structural commits are
/// on; the paths of a creation still pending after that — flag off, a
/// refusal, another writer holding the repository — leave the commit and
/// wait for the creation commit or a manual one. The caller holds the
/// repository lock.
async fn after_pending_creations(
    runtime: &GitRuntime,
    cli: &GitCli,
    host: &dyn GitHost,
    repo: &Path,
    scopes: Vec<String>,
) -> Result<(Vec<String>, Option<GitError>), GitError> {
    let held = |creations: &[PendingCreation], path: &str| {
        creations.iter().any(|creation| creation.holds(path))
    };
    let creations = space_creation::pending(cli, repo).await?;
    if creations.is_empty() {
        return Ok((scopes, None));
    }
    let files = super::staging::resolve_unheld(cli, repo, &scopes).await?;
    if !files.iter().any(|path| held(&creations, path)) {
        return Ok((scopes, None));
    }
    let creation = match commit_creations_first(runtime, cli, host, repo).await {
        Ok(_) => None,
        // The creator still writing gets its creation commit at the next
        // closing of groups, pickup or opening.
        Err(GitError::SourceBusy { .. }) => None,
        Err(error) => {
            tracing::warn!(kind = error.kind(), "creation commit refused");
            Some(error)
        }
    };
    let creations = space_creation::pending(cli, repo).await?;
    if creations.is_empty() {
        return Ok((scopes, creation));
    }
    let files = files
        .into_iter()
        .filter(|path| !held(&creations, path))
        .collect();
    Ok((files, creation))
}

/// The pending creation commits of `repo` under its write guard; nothing
/// where structural commits are off.
async fn commit_creations_first(
    runtime: &GitRuntime,
    cli: &GitCli,
    host: &dyn GitHost,
    repo: &Path,
) -> Result<usize, GitError> {
    if !super::policy::effective_user_policy(repo).auto_commit_structural {
        return Ok(0);
    }
    let repository = super::access::local_repository_root(repo)?;
    let _writes = super::write_guard::acquire(&BTreeSet::from([repository]), &[]).await?;
    space_creation::commit_pending_locked(runtime, cli, host, repo).await
}

async fn commit_parent_pointer(
    cli: &GitCli,
    root: &Path,
    child: &Path,
    intent: CommitIntent,
) -> Result<bool, GitError> {
    if !background_commit_allowed(root, intent) {
        return Ok(false);
    }
    let path =
        crate::git::path::repo_relative_from_base(root, child, crate::git::path::RootMode::Reject)?;
    ops::commit_exact_path(cli, root, &path, &format!("Update {path}")).await
}

/// Stage the paths for a system-kind commit, relative to the space root, and
/// commit under the right repo lock. `space_path` may equal `project_path`
/// for root-level spaces (inline).
#[allow(clippy::too_many_arguments)]
async fn do_commit_paths(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    project_path: &Path,
    space_path: &Path,
    git_type: SpaceGitType,
    paths: Vec<PathBuf>,
    message: &str,
) -> Result<(), GitError> {
    super::local_repair::repair_scope_best_effort(runtime, host, project_path, space_path).await;
    let cli = runtime.require_cli()?;

    let (repo, needs_pointer_update) = match git_type {
        SpaceGitType::Inline => (project_path, false),
        SpaceGitType::Independent => (space_path, false),
        SpaceGitType::Submodule => (space_path, true),
    };

    let lock = runtime.get_lock(repo).await;
    let guard = lock.lock().await;
    let paths = paths
        .iter()
        .map(|path| {
            crate::git::path::repo_relative_from_base(
                repo,
                path,
                crate::git::path::RootMode::Reject,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let immediate = commit_prepared_paths(
        runtime,
        &cli,
        host,
        repo,
        &paths,
        message,
        CommitIntent::StructuralLifecycle,
        false,
    )
    .await?;
    drop(guard);

    if immediate.created {
        finish_commit(
            runtime,
            host,
            &cli,
            project_path,
            space_path,
            repo,
            needs_pointer_update.then_some(CommitIntent::StructuralLifecycle),
        )
        .await?;
    }

    immediate.refusal()
}

#[allow(clippy::too_many_arguments)]
async fn do_commit_system(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    project_path: &Path,
    space_path: &Path,
    git_type: SpaceGitType,
    kind: SystemCommitKind,
    intent: CommitIntent,
) -> Result<(), GitError> {
    super::local_repair::repair_scope_best_effort(runtime, host, project_path, space_path).await;
    let cli = runtime.require_cli()?;
    let message = kind.message();
    let paths = kind.paths();

    let target_repo = policy_path_for_git_type(project_path, space_path, git_type).to_path_buf();
    let paths = paths
        .iter()
        .map(|path| {
            crate::git::path::repo_relative_from_base(
                &target_repo,
                &space_path.join(path),
                crate::git::path::RootMode::Reject,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let lock = runtime.get_lock(&target_repo).await;
    let guard = lock.lock().await;
    let immediate = commit_prepared_paths(
        runtime,
        &cli,
        host,
        &target_repo,
        &paths,
        message,
        intent,
        matches!(kind, SystemCommitKind::AssetsStrategy),
    )
    .await?;
    drop(guard);
    if immediate.created {
        let pointer_intent = if matches!(intent, CommitIntent::ManualExplicit) {
            intent
        } else {
            CommitIntent::StructuralLifecycle
        };
        finish_commit(
            runtime,
            host,
            &cli,
            project_path,
            space_path,
            &target_repo,
            matches!(git_type, SpaceGitType::Submodule).then_some(pointer_intent),
        )
        .await?;
    }

    immediate.refusal()
}

async fn do_commit_scaffold(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    project_path: &Path,
    space_path: &Path,
    include_readme: bool,
) -> Result<(), GitError> {
    if !space_path.exists() {
        return Ok(());
    }

    if super::local_repair::repair_scope(runtime, host, project_path, space_path).await?
        == super::local_repair::RepairOutcome::Skipped
    {
        return Ok(());
    }

    let cli = runtime.require_cli()?;
    let git_type = ops::detect_space_git_type(&cli, project_path, space_path).await?;

    let space_folder = space_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let message = "Scaffold .svode";
    match git_type {
        SpaceGitType::Inline => {
            let lock = runtime.get_lock(project_path).await;
            let _guard = lock.lock().await;
            let rel = if space_path == project_path {
                ".svode".to_string()
            } else {
                format!("{}/.svode", space_folder)
            };
            if !background_commit_allowed(project_path, CommitIntent::StructuralLifecycle) {
                return Ok(());
            }
            let mut paths = vec![".gitignore".into(), rel];
            if include_readme {
                let readme = if space_path == project_path {
                    "README.md".to_string()
                } else {
                    format!("{}/README.md", space_folder)
                };
                if project_path.join(&readme).exists() {
                    paths.push(readme);
                }
            }
            let immediate = commit_prepared_paths(
                runtime,
                &cli,
                host,
                project_path,
                &paths,
                message,
                CommitIntent::StructuralLifecycle,
                false,
            )
            .await?;
            if immediate.created {
                finish_commit(
                    runtime,
                    host,
                    &cli,
                    project_path,
                    space_path,
                    project_path,
                    None,
                )
                .await?;
            }
            immediate.refusal()
        }
        SpaceGitType::Independent => {
            let lock = runtime.get_lock(space_path).await;
            let _guard = lock.lock().await;
            if !background_commit_allowed(space_path, CommitIntent::StructuralLifecycle) {
                return Ok(());
            }
            let mut paths = vec![".gitignore".into(), ".svode".into()];
            if include_readme && space_path.join("README.md").exists() {
                paths.push("README.md".into());
            }
            let immediate = commit_prepared_paths(
                runtime,
                &cli,
                host,
                space_path,
                &paths,
                message,
                CommitIntent::StructuralLifecycle,
                false,
            )
            .await?;
            if immediate.created {
                finish_commit(
                    runtime,
                    host,
                    &cli,
                    project_path,
                    space_path,
                    space_path,
                    None,
                )
                .await?;
            }
            immediate.refusal()
        }
        SpaceGitType::Submodule => {
            let lock = runtime.get_lock(space_path).await;
            let _guard = lock.lock().await;
            if !background_commit_allowed(space_path, CommitIntent::StructuralLifecycle) {
                return Ok(());
            }
            let mut paths = vec![".gitignore".into(), ".svode".into()];
            if include_readme && space_path.join("README.md").exists() {
                paths.push("README.md".into());
            }
            let immediate = commit_prepared_paths(
                runtime,
                &cli,
                host,
                space_path,
                &paths,
                message,
                CommitIntent::StructuralLifecycle,
                false,
            )
            .await?;
            drop(_guard);
            if immediate.created {
                finish_commit(
                    runtime,
                    host,
                    &cli,
                    project_path,
                    space_path,
                    space_path,
                    Some(CommitIntent::StructuralLifecycle),
                )
                .await?;
            }
            immediate.refusal()
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_commit(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    cli: &GitCli,
    project: &Path,
    space: &Path,
    repo: &Path,
    pointer_intent: Option<CommitIntent>,
) -> Result<(), GitError> {
    host.publish_commit(space, repo);
    let pointer = if let Some(intent) = pointer_intent
        && super::version_context::project_contains(project)
    {
        let child_lock = runtime.get_lock(repo).await;
        let _child_guard = child_lock.lock().await;
        let lock = runtime.get_lock(project).await;
        let _guard = lock.lock().await;
        match host.authorize_repository(project).await {
            Ok(()) => commit_parent_pointer(cli, project, space, intent).await,
            Err(error) => Err(error),
        }
    } else {
        Ok(false)
    };
    schedule_auto_sync(host, repo);
    if pointer.unwrap_or_else(|error| {
        tracing::warn!(kind = error.kind(), "child saved; project pointer pending");
        false
    }) {
        host.publish_commit(space, project);
        // With child auto-sync enabled, its pipeline owns the parent step.
        // Otherwise root policy may publish only already available pointers.
        if !super::policy::effective_user_policy(repo).auto_sync {
            schedule_auto_sync(host, project);
        }
    }
    Ok(())
}

/// Deliver the automatic content versions that landed in `repo` and start
/// the sync its policy allows. For a Submodule Space the project pointer is
/// a structural change: it is committed right away only where structural
/// commits are on in the project (Stage 11 1.E).
pub(crate) async fn finish_content_version(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    cli: &GitCli,
    repo: &Path,
) {
    // The project in the form `repo` was given, which pointer paths need.
    let project = super::branch::parent(cli, repo)
        .await
        .ok()
        .flatten()
        .filter(|root| super::version_context::project_contains(root))
        .and_then(|root| {
            repo.ancestors()
                .skip(1)
                .find(|dir| std::fs::canonicalize(dir).is_ok_and(|dir| dir == root))
                .map(Path::to_path_buf)
        });
    match project {
        Some(project) => {
            if let Err(error) = finish_commit(
                runtime,
                host,
                cli,
                &project,
                repo,
                repo,
                Some(CommitIntent::StructuralLifecycle),
            )
            .await
            {
                tracing::warn!(kind = error.kind(), "content version delivered partly");
            }
        }
        None => {
            host.publish_commit(repo, repo);
            schedule_auto_sync(host, repo);
        }
    }
}

/// A commit only starts a background sync where the user enabled it.
pub fn schedule_auto_sync(host: &dyn GitHost, repo: &Path) {
    if super::policy::effective_user_policy(repo).auto_sync {
        host.schedule_auto_sync(repo);
    }
}

fn background_commit_allowed(config_path: &Path, intent: CommitIntent) -> bool {
    match intent {
        CommitIntent::ManualExplicit => true,
        CommitIntent::StructuralLifecycle => {
            super::policy::effective_user_policy(config_path).auto_commit_structural
        }
        CommitIntent::SystemConfig => {
            super::policy::effective_user_policy(config_path).auto_commit_system
        }
    }
}

fn policy_path_for_git_type<'a>(
    project_path: &'a Path,
    space_path: &'a Path,
    git_type: SpaceGitType,
) -> &'a Path {
    match git_type {
        SpaceGitType::Inline => project_path,
        SpaceGitType::Independent | SpaceGitType::Submodule => space_path,
    }
}

/// Aggregate multiple structural ops into a single commit message.
#[allow(dead_code)]
fn aggregate_message(ops: &[StructuralOp]) -> String {
    if ops.is_empty() {
        return "Update space".to_string();
    }

    // Collapse consecutive Reorder ops to just one Reorder overall.
    let has_reorder = ops.iter().any(|o| matches!(o, StructuralOp::Reorder));
    let non_reorder: Vec<&StructuralOp> = ops
        .iter()
        .filter(|o| !matches!(o, StructuralOp::Reorder))
        .collect();

    // If reorder only — one message.
    if non_reorder.is_empty() && has_reorder {
        return "Reorder files".to_string();
    }

    // Collect per-kind counts and items.
    let mut creates: Vec<&String> = Vec::new();
    let mut deletes: Vec<&String> = Vec::new();
    let mut moves: Vec<&String> = Vec::new();
    let mut renames: Vec<(&String, &String)> = Vec::new();
    let mut converts_to_folder: Vec<&String> = Vec::new();
    let mut converts_to_leaf: Vec<&String> = Vec::new();
    let mut make_collections: Vec<&String> = Vec::new();
    let mut duplicates: Vec<(&String, &String)> = Vec::new();
    let mut create_templates: Vec<&String> = Vec::new();
    let mut delete_templates: Vec<&String> = Vec::new();
    let mut duplicate_templates: Vec<(&String, &String)> = Vec::new();
    let mut instantiate_templates: Vec<(&String, &String)> = Vec::new();

    for op in &non_reorder {
        match op {
            StructuralOp::Create(n) => creates.push(n),
            StructuralOp::Delete(n) => deletes.push(n),
            StructuralOp::Move(n) => moves.push(n),
            StructuralOp::Rename { old, new } => renames.push((old, new)),
            StructuralOp::Reorder => {}
            StructuralOp::ConvertToFolder(n) => converts_to_folder.push(n),
            StructuralOp::ConvertToLeaf(n) => converts_to_leaf.push(n),
            StructuralOp::MakeCollection(n) => make_collections.push(n),
            StructuralOp::Duplicate { old, new } => duplicates.push((old, new)),
            StructuralOp::CreateTemplate(n) => create_templates.push(n),
            StructuralOp::DeleteTemplate(n) => delete_templates.push(n),
            StructuralOp::DuplicateTemplate { old, new } => duplicate_templates.push((old, new)),
            StructuralOp::InstantiateTemplate { title, parent } => {
                instantiate_templates.push((title, parent))
            }
        }
    }

    // UI "Make collection from leaf" is implemented as convert-to-folder
    // followed by make-collection. Collapse that batch to the user-facing op.
    let mut collapsed_converts_to_folder = converts_to_folder.clone();
    if !make_collections.is_empty() {
        collapsed_converts_to_folder.retain(|name| {
            !make_collections
                .iter()
                .any(|collection| *collection == *name)
        });
    }

    // How many distinct kinds are non-empty?
    let mut kinds = 0;
    if !creates.is_empty() {
        kinds += 1;
    }
    if !deletes.is_empty() {
        kinds += 1;
    }
    if !moves.is_empty() {
        kinds += 1;
    }
    if !renames.is_empty() {
        kinds += 1;
    }
    if !collapsed_converts_to_folder.is_empty() {
        kinds += 1;
    }
    if !converts_to_leaf.is_empty() {
        kinds += 1;
    }
    if !make_collections.is_empty() {
        kinds += 1;
    }
    if !duplicates.is_empty() {
        kinds += 1;
    }
    if !create_templates.is_empty() {
        kinds += 1;
    }
    if !delete_templates.is_empty() {
        kinds += 1;
    }
    if !duplicate_templates.is_empty() {
        kinds += 1;
    }
    if !instantiate_templates.is_empty() {
        kinds += 1;
    }
    if has_reorder {
        kinds += 1;
    }

    // Helper: render one kind as a single message segment.
    let render_creates = |items: &[&String]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!("Create {}", items[0]),
            n => format!("Create {} files", n),
        }
    };
    let render_deletes = |items: &[&String]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!("Delete {}", items[0]),
            n => format!("Delete {} files", n),
        }
    };
    let render_moves = |items: &[&String]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!("Move {}", items[0]),
            n => format!("Move {} files", n),
        }
    };
    let render_renames = |items: &[(&String, &String)]| -> String {
        match items.len() {
            0 => String::new(),
            1 if items[0].0 == items[0].1 => format!("Rename {}", items[0].0),
            1 => format!("Rename {} \u{2192} {}", items[0].0, items[0].1),
            n => format!("Rename {} files", n),
        }
    };
    let render_convert_to_folder = |items: &[&String]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!("Convert {} to folder", items[0]),
            n => format!("Convert {} entries to folder", n),
        }
    };
    let render_convert_to_leaf = |items: &[&String]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!("Convert {} to leaf", items[0]),
            n => format!("Convert {} entries to leaf", n),
        }
    };
    let render_make_collections = |items: &[&String]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!("Make collection {}", items[0]),
            n => format!("Make {} collections", n),
        }
    };
    let render_duplicates = |items: &[(&String, &String)]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!("Duplicate {} \u{2192} {}", items[0].0, items[0].1),
            n => format!("Duplicate {} entries", n),
        }
    };
    let render_create_templates = |items: &[&String]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!("Create template \"{}\"", items[0]),
            n => format!("Create {} templates", n),
        }
    };
    let render_delete_templates = |items: &[&String]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!("Delete template \"{}\"", items[0]),
            n => format!("Delete {} templates", n),
        }
    };
    let render_duplicate_templates = |items: &[(&String, &String)]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!(
                "Duplicate template \"{}\" \u{2192} \"{}\"",
                items[0].0, items[0].1
            ),
            n => format!("Duplicate {} templates", n),
        }
    };
    let render_instantiate_templates = |items: &[(&String, &String)]| -> String {
        match items.len() {
            0 => String::new(),
            1 => format!("Instantiate template \"{}\" in {}", items[0].0, items[0].1),
            n => format!("Instantiate {} templates", n),
        }
    };

    // Single kind path — cleanest.
    if kinds == 1 {
        if !creates.is_empty() {
            return render_creates(&creates);
        }
        if !deletes.is_empty() {
            return render_deletes(&deletes);
        }
        if !moves.is_empty() {
            return render_moves(&moves);
        }
        if !renames.is_empty() {
            return render_renames(&renames);
        }
        if !collapsed_converts_to_folder.is_empty() {
            return render_convert_to_folder(&collapsed_converts_to_folder);
        }
        if !converts_to_leaf.is_empty() {
            return render_convert_to_leaf(&converts_to_leaf);
        }
        if !make_collections.is_empty() {
            return render_make_collections(&make_collections);
        }
        if !duplicates.is_empty() {
            return render_duplicates(&duplicates);
        }
        if !create_templates.is_empty() {
            return render_create_templates(&create_templates);
        }
        if !delete_templates.is_empty() {
            return render_delete_templates(&delete_templates);
        }
        if !duplicate_templates.is_empty() {
            return render_duplicate_templates(&duplicate_templates);
        }
        if !instantiate_templates.is_empty() {
            return render_instantiate_templates(&instantiate_templates);
        }
        if has_reorder {
            return "Reorder files".to_string();
        }
    }

    // Mixed kinds. If total individual items is small (≤5), join per-op messages.
    let total: usize = creates.len()
        + deletes.len()
        + moves.len()
        + renames.len()
        + collapsed_converts_to_folder.len()
        + converts_to_leaf.len()
        + make_collections.len()
        + duplicates.len()
        + create_templates.len()
        + delete_templates.len()
        + duplicate_templates.len()
        + instantiate_templates.len();
    let total_with_reorder = total + if has_reorder { 1 } else { 0 };

    if total_with_reorder <= 5 {
        let mut segs: Vec<String> = Vec::new();
        // Preserve original order of ops so the message feels natural.
        for op in ops {
            match op {
                StructuralOp::Create(n) => segs.push(format!("Create {}", n)),
                StructuralOp::Delete(n) => segs.push(format!("Delete {}", n)),
                StructuralOp::Move(n) => segs.push(format!("Move {}", n)),
                StructuralOp::Rename { old, new } => {
                    segs.push(format!("Rename {} \u{2192} {}", old, new))
                }
                StructuralOp::ConvertToFolder(n) => {
                    if !make_collections.iter().any(|collection| *collection == n) {
                        segs.push(format!("Convert {} to folder", n));
                    }
                }
                StructuralOp::ConvertToLeaf(n) => segs.push(format!("Convert {} to leaf", n)),
                StructuralOp::MakeCollection(n) => segs.push(format!("Make collection {}", n)),
                StructuralOp::Duplicate { old, new } => {
                    segs.push(format!("Duplicate {} \u{2192} {}", old, new))
                }
                StructuralOp::CreateTemplate(n) => segs.push(format!("Create template \"{}\"", n)),
                StructuralOp::DeleteTemplate(n) => segs.push(format!("Delete template \"{}\"", n)),
                StructuralOp::DuplicateTemplate { old, new } => segs.push(format!(
                    "Duplicate template \"{}\" \u{2192} \"{}\"",
                    old, new
                )),
                StructuralOp::InstantiateTemplate { title, parent } => {
                    segs.push(format!("Instantiate template \"{}\" in {}", title, parent))
                }
                StructuralOp::Reorder => {
                    // Collapse — only keep first reorder occurrence.
                    if !segs.iter().any(|s| s == "Reorder files") {
                        segs.push("Reorder files".to_string());
                    }
                }
            }
        }
        return segs.join("; ");
    }

    // Many items across multiple kinds — summarize each.
    let mut parts: Vec<String> = Vec::new();
    let s = render_creates(&creates);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_deletes(&deletes);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_moves(&moves);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_renames(&renames);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_convert_to_folder(&collapsed_converts_to_folder);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_convert_to_leaf(&converts_to_leaf);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_make_collections(&make_collections);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_duplicates(&duplicates);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_create_templates(&create_templates);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_delete_templates(&delete_templates);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_duplicate_templates(&duplicate_templates);
    if !s.is_empty() {
        parts.push(s);
    }
    let s = render_instantiate_templates(&instantiate_templates);
    if !s.is_empty() {
        parts.push(s);
    }
    if has_reorder {
        parts.push("Reorder files".to_string());
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::super::policy::{GitUserPolicy, write_user_policy};
    use super::*;
    use crate::git::staging_tests::TestHost;

    /// The immediate commit of `paths` alone: whether it landed.
    async fn commit_prepared(
        cli: &GitCli,
        repo: &Path,
        paths: &[String],
        message: &str,
        intent: CommitIntent,
        optional: bool,
    ) -> Result<bool, GitError> {
        let host = TestHost::default();
        commit_prepared_paths(
            &GitRuntime::with_cli(cli.clone()),
            cli,
            &host,
            repo,
            paths,
            message,
            intent,
            optional,
        )
        .await
        .map(|immediate| immediate.created)
    }

    #[tokio::test]
    async fn staging_consumers_execute_all_policy_combinations_and_routing() {
        use crate::git::staging_tests::{cli, git, repo, write};
        let cli = cli();
        for structural in [false, true] {
            for system in [false, true] {
                for sync in [false, true] {
                    for kind in [
                        SpaceGitType::Inline,
                        SpaceGitType::Independent,
                        SpaceGitType::Submodule,
                    ] {
                        let root_tmp = repo(&cli, true).await;
                        let child_tmp = repo(&cli, true).await;
                        let root = root_tmp.path();
                        let child = if kind == SpaceGitType::Inline {
                            root.join("Исследования")
                        } else {
                            child_tmp.path().to_path_buf()
                        };
                        let target = policy_path_for_git_type(root, &child, kind);
                        write_local_git_policy(
                            target,
                            GitUserPolicy {
                                auto_sync: sync,
                                auto_commit_structural: structural,
                                auto_commit_system: system,
                                auto_commit_content: false,
                            },
                        );
                        for (intent, name, expected) in [
                            (
                                CommitIntent::StructuralLifecycle,
                                "zadachi-komplaens/lifecycle.md",
                                structural,
                            ),
                            (
                                CommitIntent::SystemConfig,
                                "Исследования/.svode/config.json",
                                system,
                            ),
                            (CommitIntent::ManualExplicit, "manual.md", true),
                        ] {
                            let abs = child.join(name);
                            let path = crate::git::path::repo_relative_from_base(
                                target,
                                &abs,
                                crate::git::path::RootMode::Reject,
                            )
                            .unwrap();
                            write(target, &path, "source mutation\n");
                            let head = git(&cli, target, &["rev-parse", "HEAD"]).await;
                            let index = git(&cli, target, &["ls-files", "--stage", "-z"]).await;
                            assert_eq!(
                                commit_prepared(
                                    &cli,
                                    target,
                                    &[path.clone()],
                                    "Policy fixture",
                                    intent,
                                    false
                                )
                                .await
                                .unwrap(),
                                expected
                            );
                            assert_eq!(
                                super::super::policy::effective_user_policy(target).auto_sync,
                                sync
                            );
                            if expected {
                                assert_ne!(git(&cli, target, &["rev-parse", "HEAD"]).await, head);
                                assert_eq!(
                                    git(&cli, target, &["show", &format!("HEAD:{path}")]).await,
                                    "source mutation\n"
                                );
                            } else {
                                assert_eq!(git(&cli, target, &["rev-parse", "HEAD"]).await, head);
                                assert_eq!(
                                    git(&cli, target, &["ls-files", "--stage", "-z"]).await,
                                    index
                                );
                            }
                            assert_eq!(std::fs::read_to_string(abs).unwrap(), "source mutation\n");
                        }
                        // The same caller reads fresh policy, rather than retaining its previous skip.
                        let path = "switched/.svode/config.json".to_string();
                        write(target, &path, "switched\n");
                        write_local_git_policy(
                            target,
                            GitUserPolicy {
                                auto_sync: sync,
                                auto_commit_structural: false,
                                auto_commit_system: false,
                                auto_commit_content: false,
                            },
                        );
                        assert!(
                            !commit_prepared(
                                &cli,
                                target,
                                &[path.clone()],
                                "Off",
                                CommitIntent::SystemConfig,
                                false
                            )
                            .await
                            .unwrap()
                        );
                        write_local_git_policy(
                            target,
                            GitUserPolicy {
                                auto_sync: sync,
                                auto_commit_structural: false,
                                auto_commit_system: true,
                                auto_commit_content: false,
                            },
                        );
                        assert!(
                            commit_prepared(
                                &cli,
                                target,
                                &[path],
                                "On",
                                CommitIntent::SystemConfig,
                                false
                            )
                            .await
                            .unwrap()
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn content_commits_enable_structural_and_system_commits_of_their_own_paths() {
        use crate::git::staging_tests::{cli, git, repo, write};
        let cli = cli();
        let tmp = repo(&cli, true).await;
        let root = tmp.path();
        super::super::policy::exclude_device_local(root);
        write_local_git_policy(
            root,
            GitUserPolicy {
                auto_sync: false,
                auto_commit_structural: false,
                auto_commit_system: false,
                auto_commit_content: true,
            },
        );
        write(root, "notes/draft.md", "unsaved draft\n");
        for (intent, path) in [
            (CommitIntent::StructuralLifecycle, "zadachi/lifecycle.md"),
            (CommitIntent::SystemConfig, "research/.svode/config.json"),
        ] {
            write(root, path, "operation\n");
            let head = git(&cli, root, &["rev-parse", "HEAD"]).await;
            assert!(
                commit_prepared(&cli, root, &[path.to_string()], "Operation", intent, false)
                    .await
                    .unwrap()
            );
            assert_ne!(git(&cli, root, &["rev-parse", "HEAD"]).await, head);
            assert_eq!(
                git(&cli, root, &["show", "--name-only", "--format=", "HEAD"]).await,
                format!("{path}\n")
            );
        }
        assert_eq!(
            git(
                &cli,
                root,
                &["status", "--porcelain", "--untracked-files=all"]
            )
            .await,
            "?? notes/draft.md\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staging_failure_stops_system_and_structural_commits_with_staged_siblings() {
        use crate::git::staging_tests::{cli, fault_cli, git, repo, write};
        let real = cli();
        for intent in [
            CommitIntent::StructuralLifecycle,
            CommitIntent::SystemConfig,
        ] {
            let tmp = repo(&real, true).await;
            let root = tmp.path();
            write_local_git_policy(
                root,
                GitUserPolicy {
                    auto_sync: true,
                    auto_commit_structural: true,
                    auto_commit_system: true,
                    auto_commit_content: false,
                },
            );
            write(root, "sibling.md", "staged sibling\n");
            git(&real, root, &["add", "sibling.md"]).await;
            let head = git(&real, root, &["rev-parse", "HEAD"]).await;
            let index = git(&real, root, &["ls-files", "--stage", "-z"]).await;
            write(root, "Исследования/config.json", "source mutation\n");
            let fault = tempfile::TempDir::new().unwrap();
            let broken = fault_cli(
                fault.path(),
                &real,
                "for arg in \"$@\"; do if [ \"$arg\" = add ]; then exit 31; fi; done",
            );
            assert!(
                commit_prepared(
                    &broken,
                    root,
                    &["Исследования/config.json".into()],
                    "Must fail",
                    intent,
                    false
                )
                .await
                .is_err()
            );
            assert_eq!(git(&real, root, &["rev-parse", "HEAD"]).await, head);
            assert_eq!(
                git(&real, root, &["ls-files", "--stage", "-z"]).await,
                index
            );
            assert_eq!(
                std::fs::read_to_string(root.join("Исследования/config.json")).unwrap(),
                "source mutation\n"
            );
        }
    }

    #[tokio::test]
    async fn assets_strategy_commit_carries_lfs_declaration_for_repository_owners() {
        use crate::git::staging_tests::{cli, git, repo, write};
        use crate::storage::config::AssetsStrategy;
        use crate::storage::lfs_declaration::apply_lfs_declaration;
        let cli = cli();
        let service =
            AutocommitService::new(Arc::new(GitRuntime::new()), Arc::new(TestHost::default()));
        for kind in [
            None,
            Some(SpaceGitType::Independent),
            Some(SpaceGitType::Submodule),
        ] {
            let tmp = repo(&cli, true).await;
            let root = tmp.path();
            let owner = match kind {
                None => root.to_path_buf(),
                Some(kind) => {
                    let child = root.join("Исследования");
                    std::fs::create_dir(&child).unwrap();
                    git(&cli, &child, &["init"]).await;
                    git(&cli, &child, &["config", "user.name", "Test"]).await;
                    git(&cli, &child, &["config", "user.email", "test@example.test"]).await;
                    write(&child, "README.md", "child baseline\n");
                    ops::commit_paths(&cli, &child, &["README.md".into()])
                        .await
                        .unwrap();
                    if kind == SpaceGitType::Submodule {
                        write(
                            root,
                            ".gitmodules",
                            "[submodule \"Исследования\"]\n\tpath = Исследования\n\turl = ./Исследования\n",
                        );
                        ops::commit_paths(
                            &cli,
                            root,
                            &[".gitmodules".into(), "Исследования".into()],
                        )
                        .await
                        .unwrap();
                    }
                    child
                }
            };
            write_local_git_policy(
                &owner,
                GitUserPolicy {
                    auto_sync: false,
                    auto_commit_structural: false,
                    auto_commit_system: true,
                    auto_commit_content: false,
                },
            );
            // Other strategies commit without a `.lfsconfig` to stage.
            write(&owner, ".gitignore", "strategy\n");
            service
                .commit_system_now(
                    root.to_path_buf(),
                    owner.clone(),
                    SystemCommitKind::AssetsStrategy,
                )
                .await
                .unwrap();
            assert!(
                git(&cli, &owner, &["show", "HEAD:.gitignore"])
                    .await
                    .starts_with("strategy\n")
            );

            apply_lfs_declaration(&owner, AssetsStrategy::LfsS3).unwrap();
            let head = git(&cli, &owner, &["rev-parse", "HEAD"]).await;
            service
                .commit_system_now(
                    root.to_path_buf(),
                    owner.clone(),
                    SystemCommitKind::AssetsStrategy,
                )
                .await
                .unwrap();
            assert_ne!(git(&cli, &owner, &["rev-parse", "HEAD"]).await, head);
            assert_eq!(
                git(&cli, &owner, &["log", "-1", "--format=%s"])
                    .await
                    .trim(),
                "Update assets strategy"
            );
            assert_eq!(
                git(&cli, &owner, &["show", "HEAD:.lfsconfig"]).await,
                "[lfs]\n\turl = https://lfs-s3.svode.invalid/\n"
            );
            assert!(
                git(&cli, &owner, &["status", "--porcelain", "--", ".lfsconfig"])
                    .await
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn project_root_with_submodule_spaces_gets_system_and_structural_commits() {
        use crate::git::staging_tests::{cli, git, submodule_project, write};
        let cli = cli();
        let (tmp, _) = submodule_project(&cli).await;
        let root = tmp.path();
        write_local_git_policy(
            root,
            GitUserPolicy {
                auto_sync: false,
                auto_commit_structural: true,
                auto_commit_system: true,
                auto_commit_content: false,
            },
        );
        let service =
            AutocommitService::new(Arc::new(GitRuntime::new()), Arc::new(TestHost::default()));

        for (kind, path, message) in [
            (
                SystemCommitKind::SpaceConfig,
                ".svode/config.json",
                "Update space config",
            ),
            (
                SystemCommitKind::AssetsStrategy,
                ".lfsconfig",
                "Update assets strategy",
            ),
        ] {
            write(root, path, "system\n");
            service
                .commit_system_now(root.to_path_buf(), root.to_path_buf(), kind)
                .await
                .unwrap();
            assert_eq!(
                git(&cli, root, &["log", "-1", "--format=%s"]).await.trim(),
                message
            );
            assert_eq!(
                git(&cli, root, &["show", &format!("HEAD:{path}")]).await,
                "system\n"
            );
        }

        write(root, "README.md", "root home\n");
        service
            .commit_scope_readme(root.to_path_buf(), root.to_path_buf())
            .await
            .unwrap();
        assert_eq!(
            git(&cli, root, &["log", "-1", "--format=%s"]).await.trim(),
            "Scaffold README"
        );
        assert_eq!(
            git(&cli, root, &["show", "--name-only", "--format=", "HEAD"])
                .await
                .trim(),
            "README.md"
        );
    }

    #[tokio::test]
    async fn immediate_operation_commits_leave_foreign_staged_changes_staged() {
        use crate::git::staging_tests::{cli, git, repo, write};
        let cli = cli();
        let tmp = repo(&cli, true).await;
        let root = tmp.path();
        super::super::policy::exclude_device_local(root);
        write_local_git_policy(
            root,
            GitUserPolicy {
                auto_sync: false,
                auto_commit_structural: true,
                auto_commit_system: true,
                auto_commit_content: false,
            },
        );
        write(root, "README.md", "# Project\n");
        git(&cli, root, &["add", "README.md"]).await;
        git(&cli, root, &["commit", "-m", "Readme"]).await;
        // Foreign changes: a staged edit, a staged new file and an unstaged
        // edit on top of it.
        write(root, "README.md", "# Project\n\nstaged edit\n");
        write(root, "draft.md", "staged draft\n");
        git(&cli, root, &["add", "README.md", "draft.md"]).await;
        write(root, "draft.md", "staged draft\nunstaged tail\n");
        async fn foreign(cli: &GitCli, root: &Path) -> (String, String) {
            (
                git(cli, root, &["ls-files", "--stage", "README.md", "draft.md"]).await,
                git(cli, root, &["diff", "--cached", "--name-only"]).await,
            )
        }
        let staged = foreign(&cli, root).await;
        assert_eq!(staged.1, "README.md\ndraft.md\n");

        let service =
            AutocommitService::new(Arc::new(GitRuntime::new()), Arc::new(TestHost::default()));
        let inline = |name: &str| root.join(name);
        let cases: [(&[&str], &str); 7] = [
            (&[".svode/config.json"], "Update space config"),
            (&[".gitignore"], "Update .gitignore"),
            (&[".lfsconfig", ".gitattributes"], "Update assets strategy"),
            (&["notes/.svode/config.json"], "Scaffold .svode"),
            (
                &["clients/.svode/config.json", "clients/README.md"],
                "Scaffold .svode",
            ),
            (&["later/README.md"], "Scaffold README"),
            (&[".svode/config.json"], "Reorder spaces"),
        ];
        for (index, (paths, message)) in cases.into_iter().enumerate() {
            for path in paths {
                write(root, path, &format!("operation {index}\n"));
            }
            if paths.contains(&".gitignore") {
                // Svode's own entries, so the later scaffold has none to add.
                ops::ensure_svode_gitignore(root).unwrap();
                ops::ensure_inline_gitignore(root).unwrap();
            }
            let head = git(&cli, root, &["rev-parse", "HEAD"]).await;
            match index {
                0 => service
                    .commit_system_now(
                        root.to_path_buf(),
                        root.to_path_buf(),
                        SystemCommitKind::SpaceConfig,
                    )
                    .await
                    .unwrap(),
                1 => service
                    .commit_system_manual_now(
                        root.to_path_buf(),
                        root.to_path_buf(),
                        SystemCommitKind::Gitignore,
                    )
                    .await
                    .unwrap(),
                2 => service
                    .commit_system_now(
                        root.to_path_buf(),
                        root.to_path_buf(),
                        SystemCommitKind::AssetsStrategy,
                    )
                    .await
                    .unwrap(),
                3 => service
                    .commit_scaffold(root.to_path_buf(), inline("notes"))
                    .await
                    .unwrap(),
                4 => service
                    .commit_scaffold_with_readme(root.to_path_buf(), inline("clients"))
                    .await
                    .unwrap(),
                5 => service
                    .commit_scope_readme(root.to_path_buf(), inline("later"))
                    .await
                    .unwrap(),
                _ => service
                    .commit_system_now(
                        root.to_path_buf(),
                        root.to_path_buf(),
                        SystemCommitKind::ReorderSpaces,
                    )
                    .await
                    .unwrap(),
            }
            assert_eq!(
                git(
                    &cli,
                    root,
                    &["rev-list", "--count", &format!("{}..HEAD", head.trim())]
                )
                .await
                .trim(),
                "1",
                "{message}: one commit"
            );
            assert_eq!(
                git(&cli, root, &["log", "-1", "--format=%s"]).await.trim(),
                message
            );
            let mut committed = git(&cli, root, &["show", "--name-only", "--format=", "HEAD"])
                .await
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>();
            committed.sort();
            let mut expected = paths
                .iter()
                .map(|path| path.to_string())
                .collect::<Vec<_>>();
            expected.sort();
            assert_eq!(committed, expected, "{message}: only its own paths");
            assert_eq!(
                foreign(&cli, root).await,
                staged,
                "{message}: foreign index"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("draft.md")).unwrap(),
                "staged draft\nunstaged tail\n"
            );
        }
        assert_eq!(
            git(
                &cli,
                root,
                &["status", "--porcelain", "--untracked-files=all"]
            )
            .await,
            "M  README.md\nAM draft.md\n"
        );
    }

    #[tokio::test]
    async fn optional_path_absence_is_not_a_failed_expected_target() {
        use crate::git::staging_tests::{cli, git, repo, write};
        let cli = cli();
        let tmp = repo(&cli, true).await;
        let root = tmp.path();
        write_local_git_policy(
            root,
            GitUserPolicy {
                auto_sync: false,
                auto_commit_structural: false,
                auto_commit_system: true,
                auto_commit_content: false,
            },
        );
        write(root, ".gitattributes", "*.png filter=lfs\n");
        let paths = SystemCommitKind::AssetsStrategy
            .paths()
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>();
        assert!(
            commit_prepared(
                &cli,
                root,
                &paths,
                "Assets",
                CommitIntent::SystemConfig,
                true
            )
            .await
            .unwrap()
        );
        assert_eq!(
            git(&cli, root, &["show", "HEAD:.gitattributes"]).await,
            "*.png filter=lfs\n"
        );
        assert!(
            commit_prepared(
                &cli,
                root,
                &["expected-missing.md".into()],
                "Failure",
                CommitIntent::SystemConfig,
                false
            )
            .await
            .is_err()
        );
        std::fs::remove_file(root.join(".gitattributes")).unwrap();
        ops::add(&cli, root, ".gitattributes").await.unwrap();
        assert!(
            commit_prepared(
                &cli,
                root,
                &paths,
                "Remove assets strategy",
                CommitIntent::SystemConfig,
                true
            )
            .await
            .unwrap()
        );
        assert!(
            !git(&cli, root, &["ls-tree", "-r", "--name-only", "HEAD"])
                .await
                .contains(".gitattributes")
        );
    }

    #[tokio::test]
    async fn child_success_root_policy_off_then_manual_pointer_only_retry() {
        use crate::git::staging_tests::{cli, git, repo, write};
        let cli = cli();
        for root_on in [false, true] {
            let tmp = repo(&cli, true).await;
            let root = tmp.path();
            let child = root.join("Исследования");
            std::fs::create_dir(&child).unwrap();
            git(&cli, &child, &["init"]).await;
            git(&cli, &child, &["config", "user.name", "Test"]).await;
            git(&cli, &child, &["config", "user.email", "test@example.test"]).await;
            write(&child, "README.md", "child baseline\n");
            ops::commit_paths(&cli, &child, &["README.md".into()])
                .await
                .unwrap();
            write(
                root,
                ".gitmodules",
                "[submodule \"Исследования\"]\n\tpath = Исследования\n\turl = ./Исследования\n",
            );
            ops::commit_paths(&cli, root, &[".gitmodules".into(), "Исследования".into()])
                .await
                .unwrap();
            write_local_git_policy(
                root,
                GitUserPolicy {
                    auto_sync: true,
                    auto_commit_structural: root_on,
                    auto_commit_system: false,
                    auto_commit_content: false,
                },
            );
            write_local_git_policy(
                &child,
                GitUserPolicy {
                    auto_sync: false,
                    auto_commit_structural: false,
                    auto_commit_system: true,
                    auto_commit_content: false,
                },
            );
            write(&child, ".svode/config.json", "child config\n");
            assert!(
                commit_prepared(
                    &cli,
                    &child,
                    &[".svode/config.json".into()],
                    "Child system",
                    CommitIntent::SystemConfig,
                    false
                )
                .await
                .unwrap()
            );
            let child_head = git(&cli, &child, &["rev-parse", "HEAD"]).await;
            let root_head = git(&cli, root, &["rev-parse", "HEAD"]).await;
            let root_index = git(&cli, root, &["ls-files", "--stage", "-z"]).await;
            assert_eq!(
                commit_parent_pointer(&cli, root, &child, CommitIntent::StructuralLifecycle)
                    .await
                    .unwrap(),
                root_on
            );
            if !root_on {
                assert_eq!(git(&cli, root, &["rev-parse", "HEAD"]).await, root_head);
                assert_eq!(
                    git(&cli, root, &["ls-files", "--stage", "-z"]).await,
                    root_index
                );
                assert!(
                    commit_parent_pointer(&cli, root, &child, CommitIntent::ManualExplicit)
                        .await
                        .unwrap()
                );
            }
            assert_eq!(git(&cli, &child, &["rev-parse", "HEAD"]).await, child_head);
            assert_eq!(
                git(&cli, root, &["rev-parse", "HEAD:Исследования"]).await,
                child_head
            );
            assert!(
                !commit_parent_pointer(&cli, root, &child, CommitIntent::ManualExplicit)
                    .await
                    .unwrap()
            );
        }
    }

    #[tokio::test]
    async fn autosync_requires_a_created_commit_and_its_own_flag() {
        use crate::git::staging_tests::{cli, git, repo, write};
        let cli = cli();
        for sync in [false, true] {
            let tmp = repo(&cli, true).await;
            let root = tmp.path();
            let remote = tempfile::TempDir::new().unwrap();
            git(&cli, remote.path(), &["init", "--bare"]).await;
            git(
                &cli,
                root,
                &["remote", "add", "origin", remote.path().to_str().unwrap()],
            )
            .await;
            let branch = git(&cli, root, &["branch", "--show-current"]).await;
            let branch = branch.trim();
            git(&cli, root, &["push", "-u", "origin", branch]).await;
            let before = git(&cli, remote.path(), &["rev-parse", branch]).await;
            write_local_git_policy(
                root,
                GitUserPolicy {
                    auto_sync: sync,
                    auto_commit_structural: false,
                    auto_commit_system: false,
                    auto_commit_content: false,
                },
            );
            write(root, "manual.md", "manual\n");
            let created = ops::commit_paths(&cli, root, &["manual.md".into()])
                .await
                .unwrap();
            super::super::sync::sync_if_enabled(&cli, root, false)
                .await
                .unwrap();
            assert_eq!(
                git(&cli, remote.path(), &["rev-parse", branch]).await,
                before
            );
            super::super::sync::sync_if_enabled(&cli, root, created)
                .await
                .unwrap();
            let remote_head = git(&cli, remote.path(), &["rev-parse", branch]).await;
            if sync {
                assert_eq!(remote_head, git(&cli, root, &["rev-parse", "HEAD"]).await);
            } else {
                assert_eq!(remote_head, before);
            }
        }
    }

    #[tokio::test]
    async fn scaffold_and_readme_scopes_use_the_same_preparation_and_structural_gate() {
        use crate::git::staging_tests::{cli, git, repo, write};
        let cli = cli();
        for enabled in [false, true] {
            for prefix in ["", "Исследования/", "zadachi-komplaens/"] {
                let tmp = repo(&cli, true).await;
                let root = tmp.path();
                write_local_git_policy(
                    root,
                    GitUserPolicy {
                        auto_sync: false,
                        auto_commit_structural: enabled,
                        auto_commit_system: !enabled,
                        auto_commit_content: false,
                    },
                );
                write(root, &format!("{prefix}.svode/config.json"), "config\n");
                write(root, &format!("{prefix}.svode/index.db"), "local\n");
                write(root, &format!("{prefix}README.md"), "readme\n");
                ops::ensure_svode_gitignore(root).unwrap();
                let before = git(&cli, root, &["ls-files", "--stage", "-z"]).await;
                let paths = vec![".gitignore".into(), format!("{prefix}.svode")];
                assert_eq!(
                    commit_prepared(
                        &cli,
                        root,
                        &paths,
                        "Scaffold",
                        CommitIntent::StructuralLifecycle,
                        false
                    )
                    .await
                    .unwrap(),
                    enabled
                );
                let tree = git(&cli, root, &["ls-tree", "-r", "--name-only", "HEAD"]).await;
                assert_eq!(tree.contains("config.json"), enabled);
                assert!(!tree.contains("index.db"));
                assert!(!tree.contains("README.md"));
                if !enabled {
                    assert_eq!(
                        git(&cli, root, &["ls-files", "--stage", "-z"]).await,
                        before
                    );
                }
                assert_eq!(
                    commit_prepared(
                        &cli,
                        root,
                        &[format!("{prefix}README.md")],
                        "Readme",
                        CommitIntent::StructuralLifecycle,
                        false
                    )
                    .await
                    .unwrap(),
                    enabled
                );
            }
        }
    }

    fn s(x: &str) -> String {
        x.to_string()
    }

    /// Legacy shared Git automation in `.svode/config.json` is never a policy
    /// source; only the device-local config decides.
    fn write_git_config(path: &Path, git: LegacySharedGitConfig) {
        std::fs::create_dir_all(path.join(".svode")).unwrap();
        std::fs::write(
            path.join(".svode/config.json"),
            serde_json::json!({
                "name": "Space",
                "description": "",
                "icon": "folder",
                "git": {
                    "autoSync": git.auto_sync,
                    "autoCommitStructural": git.auto_commit_structural,
                    "autoCommitSystem": git.auto_commit_system,
                },
            })
            .to_string(),
        )
        .expect("write space config");
    }

    struct LegacySharedGitConfig {
        auto_sync: Option<bool>,
        auto_commit_structural: Option<bool>,
        auto_commit_system: Option<bool>,
    }

    fn write_local_git_policy(path: &Path, policy: GitUserPolicy) {
        std::fs::create_dir_all(path.join(".svode")).unwrap();
        write_user_policy(path, &policy).expect("write local git policy");
    }

    #[test]
    fn guarded_exact_path_preflight_covers_policy_target_and_index_matrix() {
        assert_eq!(
            classify_guarded_exact_path_preflight(false, false, false),
            GuardedExactPathPlan::Pending(ExactPathPendingReason::PolicyOff)
        );
        assert_eq!(
            classify_guarded_exact_path_preflight(true, true, false),
            GuardedExactPathPlan::Pending(ExactPathPendingReason::TargetDirty)
        );
        assert_eq!(
            classify_guarded_exact_path_preflight(true, false, true),
            GuardedExactPathPlan::Pending(ExactPathPendingReason::IndexStaged)
        );
        assert_eq!(
            classify_guarded_exact_path_preflight(true, false, false),
            GuardedExactPathPlan::Eligible
        );
        assert_eq!(
            classify_guarded_exact_path_preflight(false, true, true),
            GuardedExactPathPlan::Pending(ExactPathPendingReason::PolicyOff)
        );
    }

    #[test]
    fn background_policy_reads_local_git_user_policy() {
        let temp = tempfile::tempdir().expect("temp dir");
        let project = temp.path().join("project");
        let inline_space = project.join("docs");

        write_git_config(
            &project,
            LegacySharedGitConfig {
                auto_sync: Some(true),
                auto_commit_structural: Some(true),
                auto_commit_system: Some(true),
            },
        );
        write_git_config(
            &inline_space,
            LegacySharedGitConfig {
                auto_sync: Some(true),
                auto_commit_structural: Some(true),
                auto_commit_system: Some(true),
            },
        );
        write_local_git_policy(
            &inline_space,
            GitUserPolicy {
                auto_sync: true,
                auto_commit_structural: true,
                auto_commit_system: true,
                auto_commit_content: false,
            },
        );

        assert!(!super::super::policy::effective_user_policy(&project).auto_sync);
        assert!(super::super::policy::effective_user_policy(&inline_space).auto_sync);
        assert!(!background_commit_allowed(
            &project,
            CommitIntent::StructuralLifecycle
        ));
        assert!(background_commit_allowed(
            &inline_space,
            CommitIntent::StructuralLifecycle
        ));
        assert!(!background_commit_allowed(
            &project,
            CommitIntent::SystemConfig
        ));
        assert!(background_commit_allowed(
            &inline_space,
            CommitIntent::SystemConfig
        ));
    }

    #[test]
    fn all_64_child_root_policy_tuples_preserve_each_commit_and_sync_intent() {
        for child_bits in 0..8 {
            for root_bits in 0..8 {
                let temp = tempfile::tempdir().unwrap();
                let root = temp.path().join("project");
                let child = root.join("space");
                std::fs::create_dir_all(&child).unwrap();
                for (repo, bits) in [(&child, child_bits), (&root, root_bits)] {
                    write_local_git_policy(
                        repo,
                        GitUserPolicy {
                            auto_sync: bits & 4 != 0,
                            auto_commit_structural: bits & 2 != 0,
                            auto_commit_system: bits & 1 != 0,
                            auto_commit_content: false,
                        },
                    );
                    for (intent, expected) in [
                        (CommitIntent::ManualExplicit, true),
                        (CommitIntent::StructuralLifecycle, bits & 2 != 0),
                        (CommitIntent::SystemConfig, bits & 1 != 0),
                    ] {
                        let created = background_commit_allowed(repo, intent);
                        assert_eq!(created, expected, "tuple {child_bits}/{root_bits}");
                        let mut triggers = 0;
                        // Production callbacks are dispatched only for a commit receipt.
                        if created {
                            let host = TestHost::default();
                            schedule_auto_sync(&host, repo);
                            triggers += host.auto_syncs.lock().unwrap().len();
                        }
                        assert_eq!(triggers, usize::from(expected && bits & 4 != 0));
                    }
                    assert_eq!(
                        super::super::operations::Intent::Sync { background: true }.admitted(repo),
                        bits & 4 != 0
                    );
                    assert!(
                        super::super::operations::Intent::Sync { background: false }.admitted(repo)
                    );
                    assert!(super::super::operations::Intent::Push.admitted(repo));
                    assert!(super::super::operations::Intent::Publish.admitted(repo));
                }
                // A local structural/system child commit permits a local pointer
                // via Troot regardless of Sroot or Yroot. Parent process groups
                // separately check new vs pre-existing pointer publication.
                for (intent, child_allowed) in [
                    (CommitIntent::StructuralLifecycle, child_bits & 2 != 0),
                    (CommitIntent::SystemConfig, child_bits & 1 != 0),
                ] {
                    let allowed = background_commit_allowed(&child, intent)
                        && background_commit_allowed(&root, CommitIntent::StructuralLifecycle);
                    assert_eq!(allowed, child_allowed && root_bits & 2 != 0);
                }
            }
        }
    }

    #[test]
    fn single_create() {
        let ops = vec![StructuralOp::Create(s("meeting.md"))];
        assert_eq!(aggregate_message(&ops), "Create meeting.md");
    }

    #[test]
    fn multi_create_same_kind() {
        let ops = vec![
            StructuralOp::Create(s("a.md")),
            StructuralOp::Create(s("b.md")),
            StructuralOp::Create(s("c.md")),
        ];
        assert_eq!(aggregate_message(&ops), "Create 3 files");
    }

    #[test]
    fn multi_delete_same_kind() {
        let ops = vec![
            StructuralOp::Delete(s("a.md")),
            StructuralOp::Delete(s("b.md")),
        ];
        assert_eq!(aggregate_message(&ops), "Delete 2 files");
    }

    #[test]
    fn single_rename() {
        let ops = vec![StructuralOp::Rename {
            old: s("old.md"),
            new: s("new.md"),
        }];
        assert_eq!(aggregate_message(&ops), "Rename old.md \u{2192} new.md");
    }

    #[test]
    fn single_safe_rename_omits_repeated_target() {
        let ops = vec![StructuralOp::Rename {
            old: s("collection entry"),
            new: s("collection entry"),
        }];
        assert_eq!(aggregate_message(&ops), "Rename collection entry");
    }

    #[test]
    fn multi_rename() {
        let ops = vec![
            StructuralOp::Rename {
                old: s("a.md"),
                new: s("a2.md"),
            },
            StructuralOp::Rename {
                old: s("b.md"),
                new: s("b2.md"),
            },
            StructuralOp::Rename {
                old: s("c.md"),
                new: s("c2.md"),
            },
        ];
        assert_eq!(aggregate_message(&ops), "Rename 3 files");
    }

    #[test]
    fn single_move() {
        let ops = vec![StructuralOp::Move(s("x.md"))];
        assert_eq!(aggregate_message(&ops), "Move x.md");
    }

    #[test]
    fn multi_move() {
        let ops = vec![
            StructuralOp::Move(s("a.md")),
            StructuralOp::Move(s("b.md")),
            StructuralOp::Move(s("c.md")),
            StructuralOp::Move(s("d.md")),
        ];
        assert_eq!(aggregate_message(&ops), "Move 4 files");
    }

    #[test]
    fn reorder_only() {
        let ops = vec![StructuralOp::Reorder];
        assert_eq!(aggregate_message(&ops), "Reorder files");
    }

    #[test]
    fn reorder_collapses() {
        let ops = vec![
            StructuralOp::Reorder,
            StructuralOp::Reorder,
            StructuralOp::Reorder,
        ];
        assert_eq!(aggregate_message(&ops), "Reorder files");
    }

    #[test]
    fn mixed_small_joins() {
        let ops = vec![
            StructuralOp::Create(s("meeting.md")),
            StructuralOp::Delete(s("draft.md")),
        ];
        assert_eq!(
            aggregate_message(&ops),
            "Create meeting.md; Delete draft.md"
        );
    }

    #[test]
    fn collection_conversion_messages() {
        let ops = vec![StructuralOp::ConvertToFolder(s("tasks"))];
        assert_eq!(aggregate_message(&ops), "Convert tasks to folder");

        let ops = vec![StructuralOp::ConvertToLeaf(s("tasks.md"))];
        assert_eq!(aggregate_message(&ops), "Convert tasks.md to leaf");
    }

    #[test]
    fn make_collection_chain_collapses() {
        let ops = vec![
            StructuralOp::ConvertToFolder(s("tasks")),
            StructuralOp::MakeCollection(s("tasks")),
        ];
        assert_eq!(aggregate_message(&ops), "Make collection tasks");
    }

    #[test]
    fn duplicate_page_message() {
        let ops = vec![StructuralOp::Duplicate {
            old: s("tasks"),
            new: s("tasks-copy"),
        }];
        assert_eq!(
            aggregate_message(&ops),
            "Duplicate tasks \u{2192} tasks-copy"
        );
    }

    #[test]
    fn template_messages() {
        let ops = vec![StructuralOp::CreateTemplate(s("Meeting"))];
        assert_eq!(aggregate_message(&ops), "Create template \"Meeting\"");

        let ops = vec![StructuralOp::DeleteTemplate(s("Meeting"))];
        assert_eq!(aggregate_message(&ops), "Delete template \"Meeting\"");

        let ops = vec![StructuralOp::DuplicateTemplate {
            old: s("Meeting"),
            new: s("Meeting (copy)"),
        }];
        assert_eq!(
            aggregate_message(&ops),
            "Duplicate template \"Meeting\" \u{2192} \"Meeting (copy)\""
        );

        let ops = vec![StructuralOp::InstantiateTemplate {
            title: s("Meeting"),
            parent: s("projects"),
        }];
        assert_eq!(
            aggregate_message(&ops),
            "Instantiate template \"Meeting\" in projects"
        );
    }

    #[test]
    fn mixed_large_summarizes() {
        let ops = vec![
            StructuralOp::Create(s("a.md")),
            StructuralOp::Create(s("b.md")),
            StructuralOp::Create(s("c.md")),
            StructuralOp::Delete(s("d.md")),
            StructuralOp::Delete(s("e.md")),
            StructuralOp::Move(s("f.md")),
        ];
        assert_eq!(
            aggregate_message(&ops),
            "Create 3 files; Delete 2 files; Move f.md"
        );
    }

    #[test]
    fn empty_fallback() {
        let ops: Vec<StructuralOp> = Vec::new();
        assert_eq!(aggregate_message(&ops), "Update space");
    }
}
