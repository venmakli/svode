use super::GitError;
use super::cli::GitCli;
use super::host::GitHost;
use super::operations::{
    Completion, Intent, Output, ParentEvidence, Request, SharedError, Snapshot,
};
use super::publication::{LfsSend, PublicationBlockReason, SpaceBlockClass};
use super::state::GitRuntime;
use super::sync::{SyncMode, SyncResult};
use super::transfer::TransferObserver;
use super::{access, branch, ops};
use crate::storage::lfs_unsent::{Resend, SendStop, resend, unsent};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    #[serde(flatten)]
    pub(crate) child: SyncResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) parent: Option<ParentPublication>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) remote_status: Option<ops::GitStatus>,
}

impl SyncReport {
    /// The repository itself synced, whatever happened to its parent.
    pub fn synced(&self) -> bool {
        matches!(self.child, SyncResult::Success { .. })
    }
    pub fn retry_same_context(&self) -> bool {
        matches!(
            self.child,
            SyncResult::IntegrationAfterTurn | SyncResult::AuthRequired { .. }
        ) || self.parent.as_ref().is_some_and(|parent| {
            matches!(
                parent.result,
                Some(SyncResult::IntegrationAfterTurn | SyncResult::AuthRequired { .. })
            ) || parent.error.is_some()
        })
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParentPublication {
    pub(crate) repository: String,
    pub(crate) pointer: PointerState,
    pub(crate) target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) result: Option<SyncResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<SharedError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) policy_skipped: Option<bool>,
    /// Unpublished project commits that kept the pointer local after an
    /// explicit Space sync while project auto-sync is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) unpublished_commits: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerState {
    Pending,
    Local,
    Published,
    /// The project records a Space revision this checkout does not contain.
    Newer,
}

/// Lock order is child then root, matching clone, manual save and Actors.
/// Root-only operations never acquire child locks or initiate child writes.
/// A background project sync refused by Spaces with local commits publishes
/// those whose own auto-sync allows it, each as its own child operation after
/// the project operation has released its lock.
pub async fn sync(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    repo: &Path,
    background: bool,
) -> Result<SyncReport, SharedError> {
    sync_project(runtime, host, repo, Intent::Sync { background }).await
}

/// The background [`sync`] of the revision the fetch for the counters
/// observed inside the rhythm's gap (DF-285): it integrates and publishes
/// without checking the remote of `repo` again.
pub async fn sync_observed(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    repo: &Path,
) -> Result<SyncReport, SharedError> {
    sync_project(runtime, host, repo, Intent::SyncObserved).await
}

async fn sync_project(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    repo: &Path,
    intent: Intent,
) -> Result<SyncReport, SharedError> {
    let background = intent.background();
    let result = sync_report(runtime, host, repo, intent.clone()).await;
    let Err(error) = &result else {
        return result;
    };
    let (
        true,
        GitError::PublicationBlocked {
            repository,
            reason: PublicationBlockReason::Spaces { spaces },
        },
    ) = (background, &**error)
    else {
        return result;
    };
    let root = Path::new(repository);
    let taken = spaces
        .iter()
        .filter(|space| {
            space.class == SpaceBlockClass::LocalCommits
                && super::policy::effective_user_policy(&root.join(&space.path)).auto_sync
        })
        .map(|space| space.path.clone())
        .collect::<Vec<_>>();
    if taken.is_empty() {
        return result;
    }
    let published = publish_taken(runtime, host, root, taken, spaces.len(), intent).await;
    match (published.project, published.project_error) {
        (Some(report), _) => Ok(report),
        (None, Some(error)) => Err(error),
        (None, None) => result,
    }
}

/// What happened to one Space a project publication took.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceStep {
    /// Gitlink path relative to the project, as the publication refusal lists it.
    pub path: String,
    pub status: SpaceStepStatus,
    /// The Space sync with its pointer step, when the sync ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<SyncReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<SharedError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceStepStatus {
    Published,
    Failed,
    /// A background step its Space policy or access did not admit.
    NotRun,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpacesPublication {
    pub spaces: Vec<SpaceStep>,
    /// The project sync, run once when the taken Spaces were every blocker
    /// and all of them were published.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<SyncReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_error: Option<SharedError>,
}

/// Publish the given Spaces a fresh proof still blocks with local commits,
/// one at a time through their explicit sync, then sync the project once if
/// they were all of its blockers. Spaces outside the set and blockers of
/// other classes are left untouched.
pub async fn publish_spaces(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    project: &Path,
    spaces: &[String],
) -> Result<SpacesPublication, SharedError> {
    let cli = runtime.require_cli()?;
    let root = access::resolve_repository(&cli, project).await?;
    // The proof holds only the project lock, like a project push; it is
    // released before any Space lock is taken.
    let blockers = {
        let lock = runtime.get_lock(&root).await;
        let _guard = lock.lock().await;
        super::publication::blocked_spaces(&cli, &root).await?
    };
    let taken = blockers
        .iter()
        .filter(|space| {
            space.class == SpaceBlockClass::LocalCommits && spaces.contains(&space.path)
        })
        .map(|space| space.path.clone())
        .collect();
    Ok(publish_taken(
        runtime,
        host,
        &root,
        taken,
        blockers.len(),
        Intent::Sync { background: false },
    )
    .await)
}

async fn publish_taken(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    root: &Path,
    taken: Vec<String>,
    blockers: usize,
    project: Intent,
) -> SpacesPublication {
    let background = project.background();
    let complete = taken.len() == blockers;
    let mut steps = Vec::with_capacity(taken.len());
    for path in taken {
        let space = root.join(&path);
        let intent = Intent::PublishSpace { background };
        let step = if !intent.admitted(&space) {
            SpaceStep {
                path,
                status: SpaceStepStatus::NotRun,
                report: None,
                error: None,
            }
        } else {
            match request(runtime, host, &space, intent).await {
                Ok(Output::Sync(report)) => SpaceStep {
                    path,
                    status: if matches!(report.child, SyncResult::Success { .. }) {
                        SpaceStepStatus::Published
                    } else {
                        SpaceStepStatus::Failed
                    },
                    report: Some(report),
                    error: None,
                },
                Ok(_) => unreachable!("Space sync returned a different intent"),
                Err(error) => SpaceStep {
                    path,
                    // The background sync of a Space skips it without access.
                    status: if background
                        && matches!(&*error, GitError::RepositoryAccessDenied { .. })
                    {
                        SpaceStepStatus::NotRun
                    } else {
                        SpaceStepStatus::Failed
                    },
                    report: None,
                    error: Some(error),
                },
            }
        };
        steps.push(step);
    }
    let mut publication = SpacesPublication {
        spaces: steps,
        project: None,
        project_error: None,
    };
    if complete
        && publication
            .spaces
            .iter()
            .all(|step| step.status == SpaceStepStatus::Published)
    {
        match sync_report(runtime, host, root, project).await {
            Ok(report) => publication.project = Some(report),
            Err(error) => publication.project_error = Some(error),
        }
    }
    publication
}

/// «Слить служебные файлы Svode»: merges the conflicted service files of the
/// merge in `repo` by the rule set (all, or the repository-relative `paths`),
/// then continues the merge and publishes once no path is left in conflict.
pub async fn merge_service_files(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    repo: &Path,
    paths: Option<Vec<String>>,
) -> Result<SyncReport, SharedError> {
    sync_report(runtime, host, repo, Intent::MergeServiceFiles { paths }).await
}

/// Resolves the conflicted text file at `path` (relative to `requested`, a
/// path in its repository) by the person's choice, then continues the
/// merge as resolving a path does (1.F).
pub async fn resolve_file(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    requested: &Path,
    path: &str,
    resolution: super::conflict_file::FileResolution,
) -> Result<SyncReport, SharedError> {
    let cli = runtime.require_cli()?;
    let (_, prefix) = super::conflict_file::repository_of(&cli, requested).await?;
    let path = super::conflict_file::repository_path(&prefix, path)?;
    sync_report(
        runtime,
        host,
        requested,
        Intent::ResolveFile { path, resolution },
    )
    .await
}

/// Inspect the repairable configuration conflict under the repository lock.
pub async fn inspect_config_repair(runtime: &GitRuntime, root: &Path) -> Result<(), GitError> {
    let cli = runtime.require_cli()?;
    let lock = runtime.get_lock(root).await;
    let _guard = lock.lock().await;
    super::conflict_file::config_repair_conflict(&cli, root).await
}

/// The same conflict view with a version bound to its protected source.
pub async fn read_config_repair(
    runtime: &GitRuntime,
    root: &Path,
) -> Result<super::conflict_file::ConflictFile, GitError> {
    use super::conflict_file::{self, CONFIG_PATH};
    let cli = runtime.require_cli()?;
    let lock = runtime.get_lock(root).await;
    let _guard = lock.lock().await;
    conflict_file::config_repair_conflict(&cli, root).await?;
    let mut file = conflict_file::read(&cli, root, CONFIG_PATH).await?;
    file.version = conflict_file::config_repair_version(&cli, root, &file.version).await?;
    Ok(file)
}

/// Resolve only the registered configuration, using the ordinary merge writer
/// and author. The caller keeps its repair claim through the source readback.
pub async fn repair_config(
    runtime: &GitRuntime,
    root: &Path,
    resolution: super::conflict_file::FileResolution,
    review_version: &str,
    source_current: &(dyn Fn(&same_file::Handle) -> bool + Sync),
) -> Result<(SyncResult, Option<Vec<u8>>), GitError> {
    let cli = runtime.require_cli()?;
    let lock = runtime.get_lock(root).await;
    let _guard = lock.lock().await;
    if !source_current(&same_file::Handle::from_path(
        root.join(super::conflict_file::CONFIG_PATH),
    )?) {
        return Err(GitError::PathNotAccessible(root.display().to_string()));
    }
    use super::conflict_file::{
        self, CONFIG_PATH, FileResolution, ProtectedConfigResolution, ResolutionFinding,
    };

    conflict_file::config_repair_conflict(&cli, root).await?;
    let current = conflict_file::read(&cli, root, CONFIG_PATH).await?;
    if conflict_file::config_repair_version(&cli, root, &current.version).await? != review_version {
        return Ok((
            SyncResult::Unresolved {
                path: CONFIG_PATH.into(),
                finding: ResolutionFinding::Changed,
            },
            None,
        ));
    }
    let resolution = match resolution {
        FileResolution::Places { choices, .. } => FileResolution::Places {
            version: current.version.clone(),
            choices,
        },
        FileResolution::Side { .. } => resolution,
        _ => return Err(GitError::PathNotAccessible(root.display().to_string())),
    };
    let resolution = FileResolution::ConfigRepair {
        expected_version: current.version,
        resolution: Box::new(resolution),
    };
    let mut resolved_contents = None;
    let repair = async {
        runtime
            .merges
            .run(
                runtime,
                &cli,
                root,
                super::merge_work::MergeAction::Resolve,
                Box::pin(super::conflict_file::resolve_checked(
                    &cli,
                    root,
                    super::conflict_file::CONFIG_PATH,
                    &resolution,
                    Some(ProtectedConfigResolution {
                        review_version,
                        source_current,
                        resolved_contents: &mut resolved_contents,
                    }),
                )),
            )
            .await
    };
    let child = if super::version_context::VersionWork::current().is_none() {
        runtime
            .version_work(super::version_context::AuthorSource::GitConfig)
            .scope(repair)
            .await?
    } else {
        repair.await?
    };
    Ok((child, resolved_contents))
}

/// Continues a sync merge with the paths the user resolved (relative to `repo`).
pub async fn resolve(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    repo: &Path,
    paths: Vec<String>,
) -> Result<SyncReport, SharedError> {
    sync_report(runtime, host, repo, Intent::Resolve { paths }).await
}

async fn sync_report(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    repo: &Path,
    intent: Intent,
) -> Result<SyncReport, SharedError> {
    match request(runtime, host, repo, intent).await? {
        Output::Sync(mut report) => {
            if report.remote_status.is_some() {
                let cli = runtime.require_cli()?;
                let repository = access::resolve_repository(&cli, repo).await?;
                if std::fs::canonicalize(repo).map_err(GitError::from)? != repository {
                    let lock = runtime.get_lock(&repository).await;
                    let _guard = lock.lock().await;
                    report.remote_status = ops::status_with_remote_counts(&cli, repo)
                        .await
                        .ok()
                        .map(|mut status| {
                            status.repository = Some(repository.to_string_lossy().into_owned());
                            status
                        });
                }
            }
            Ok(report)
        }
        _ => unreachable!("sync request returned a different intent"),
    }
}

pub(crate) async fn request(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    repo: &Path,
    intent: Intent,
) -> Result<Output, SharedError> {
    let cli = runtime.require_cli()?;
    let owned_runtime = runtime.clone();
    let owned_host = host.clone();
    let operation = Box::pin(runtime.operations().run(cli, repo, intent, move |request| {
        Box::pin(async move { execute(&owned_runtime, &owned_host, request).await })
    }));
    if runtime.version_authority_active()
        && super::version_context::VersionWork::current().is_none()
    {
        runtime
            .version_work(super::version_context::AuthorSource::GitConfig)
            .scope(operation)
            .await
    } else {
        operation.await
    }
}

pub async fn push(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    path: &Path,
    publish: bool,
) -> Result<ops::GitStatus, SharedError> {
    let intent = if publish {
        Intent::Publish
    } else {
        Intent::Push
    };
    let Output::Status(status) = request(runtime, host, path, intent).await? else {
        unreachable!("push result")
    };
    caller_status(runtime, path, status).await
}

/// Cancel the sync stopped by a merge conflict: the repository returns to
/// its HEAD before the merge, with the incoming changes not applied.
pub async fn abort_merge(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    path: &Path,
) -> Result<ops::GitStatus, SharedError> {
    let Output::Status(status) = request(runtime, host, path, Intent::AbortMerge).await? else {
        unreachable!("abort result")
    };
    caller_status(runtime, path, status).await
}

/// «Отменить <операцию>» of the stop «Идёт операция Git» (1.F): the stopped
/// rebase, cherry-pick, revert or sequencer is aborted, and the branch and
/// the files return to the state before it. `expected_head` is the HEAD of
/// the [`super::operation_stop::SequenceCommits`] the confirmation listed for
/// a sequence of cherry-picks or reverts; see [`super::operation_stop::abort`].
pub async fn abort_operation(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    path: &Path,
    expected_head: Option<String>,
) -> Result<ops::GitStatus, SharedError> {
    let intent = Intent::AbortOperation { expected_head };
    let Output::Status(status) = request(runtime, host, path, intent).await? else {
        unreachable!("abort result")
    };
    caller_status(runtime, path, status).await
}

async fn caller_status(
    runtime: &Arc<GitRuntime>,
    path: &Path,
    mut status: ops::GitStatus,
) -> Result<ops::GitStatus, SharedError> {
    let cli = runtime.require_cli()?;
    let repository = access::resolve_repository(&cli, path).await?;
    status.repository = Some(repository.to_string_lossy().into_owned());
    if std::fs::canonicalize(path).map_err(GitError::from)? == repository {
        return Ok(status);
    }
    // The operation is repository-scoped; each inline caller keeps its
    // original display/status scope. This read never starts another publisher.
    let lock = runtime.get_lock(&repository).await;
    let _guard = lock.lock().await;
    let mut status = ops::status(&cli, path).await?;
    status.repository = Some(repository.to_string_lossy().into_owned());
    Ok(status)
}

async fn execute(runtime: &GitRuntime, host: &Arc<dyn GitHost>, request: Request) -> Completion {
    let repo = request.repo.as_path();
    let observer: Arc<dyn TransferObserver> = host.clone();
    let host = host.as_ref();
    if !request.intent.reader() {
        host.publish_sync_state(repo, true, request.intent.background(), None, None);
    }
    let sent = send_ahead(runtime, host, &observer, &request).await;
    let lock = runtime.get_lock(repo).await;
    let _guard = lock.lock().await;
    let mut before = request.snapshot.clone();
    let mut after = before.clone();
    let mut parent_evidence = request
        .previous
        .as_ref()
        .and_then(|done| done.parent.clone());
    let mut read_sync = None;
    let result = async {
        let cli = runtime.require_cli()?.reporting_transfers_to(observer);
        let cli = cli.with_lfs_send_failures(sent);
        before = Snapshot::read(&cli, repo).await?;
        if before.target != request.snapshot.target {
            return Err(super::operations::target_changed(repo));
        }
        if request.intent.reader() {
            read_sync = super::readers::covered_sync(request.previous.as_ref(), &before).cloned();
        }
        let mut result = match &request.intent {
            Intent::Sync { background } => Box::pin(sync_locked(
                runtime,
                host,
                &cli,
                repo,
                SyncMode::of(*background),
                Step::Sync,
                true,
                &request,
                &mut parent_evidence,
            ))
            .await
            .map(Output::Sync),
            Intent::SyncObserved => Box::pin(sync_locked(
                runtime,
                host,
                &cli,
                repo,
                SyncMode::Observed,
                Step::Sync,
                true,
                &request,
                &mut parent_evidence,
            ))
            .await
            .map(Output::Sync),
            Intent::PublishSpace { background } => Box::pin(sync_locked(
                runtime,
                host,
                &cli,
                repo,
                SyncMode::of(*background),
                Step::Sync,
                false,
                &request,
                &mut parent_evidence,
            ))
            .await
            .map(Output::Sync),
            Intent::Resolve { paths } => Box::pin(sync_locked(
                runtime,
                host,
                &cli,
                repo,
                SyncMode::Explicit,
                Step::Resolve(paths),
                true,
                &request,
                &mut parent_evidence,
            ))
            .await
            .map(Output::Sync),
            Intent::MergeServiceFiles { paths } => Box::pin(sync_locked(
                runtime,
                host,
                &cli,
                repo,
                SyncMode::Explicit,
                Step::MergeServiceFiles(paths.as_deref()),
                true,
                &request,
                &mut parent_evidence,
            ))
            .await
            .map(Output::Sync),
            Intent::ResolveFile { path, resolution } => Box::pin(sync_locked(
                runtime,
                host,
                &cli,
                repo,
                SyncMode::Explicit,
                Step::ResolveFile(path, resolution),
                true,
                &request,
                &mut parent_evidence,
            ))
            .await
            .map(Output::Sync),
            Intent::Push | Intent::Publish => {
                direct_push_locked(host, &cli, repo, request.intent == Intent::Publish)
                    .await
                    .map(Output::Status)
            }
            Intent::AbortMerge => runtime
                .merges
                .run(
                    runtime,
                    &cli,
                    repo,
                    super::merge_work::MergeAction::Abort,
                    Box::pin(abort_merge_locked(host, &cli, repo)),
                )
                .await
                .map(Output::Status),
            Intent::AbortOperation { expected_head } => {
                abort_operation_locked(host, &cli, repo, expected_head.as_deref())
                    .await
                    .map(Output::Status)
            }
            Intent::RetryParent {
                head,
                parent,
                target,
            } => retry_parent_locked(
                runtime,
                host,
                &cli,
                repo,
                head,
                parent,
                target,
                &mut parent_evidence,
            )
            .await
            .map(Output::Parent),
            Intent::FetchStatus => {
                match super::readers::fetch_status(&cli, repo, request.previous.as_ref(), &before)
                    .await
                {
                    Ok((status, fetched)) => {
                        if fetched {
                            host.invalidate_actor_space(repo).await;
                        }
                        Ok(Output::Status(status))
                    }
                    Err(error) => {
                        if !error.is_local_failure() {
                            host.invalidate_repository_access(&cli, repo).await;
                        }
                        Err(error)
                    }
                }
            }
            Intent::InspectPublication => inspect_reader(
                runtime,
                host,
                &cli,
                repo,
                request.previous.as_ref(),
                &before,
            )
            .await
            .map(Output::Inspection),
        };
        after = Snapshot::read(&cli, repo)
            .await
            .unwrap_or_else(|_| before.clone());
        if request.intent.reader() {
            if after != before || result.is_err() {
                read_sync = None;
            }
            if after.target != before.target
                || after.head != before.head
                || (request.intent == Intent::InspectPublication && after != before)
            {
                return Err(super::operations::target_changed(repo));
            }
        }
        if let Ok(Output::Sync(report)) = &mut result {
            if let SyncResult::Success { published_head, .. } = &report.child {
                if !after.publication_covers(&before, published_head) {
                    report.remote_status = None;
                }
            }
        }
        result
    }
    .await;
    let result = result.map_err(SharedError::from);
    if !request.intent.reader() {
        host.publish_sync_state(
            repo,
            false,
            request.intent.background(),
            match &result {
                Ok(Output::Sync(report)) => Some(report),
                _ => None,
            },
            result.as_ref().err(),
        );
    }
    Completion {
        result,
        before,
        after,
        parent: parent_evidence,
        read_sync,
    }
}

/// DF-369 R2: before a publishing operation takes the repository lock, the
/// LFS content of the commits it would push is sent, for its repository and
/// for the project it then publishes, after the send queue each of them
/// keeps (DF-377 R4). The repositories whose content could not be sent are
/// returned with why: their push goes without the LFS content (DF-377 R3),
/// and an unreachable file server is not contacted again (DF-378 R4).
async fn send_ahead(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    observer: &Arc<dyn TransferObserver>,
    request: &Request,
) -> BTreeMap<PathBuf, SendStop> {
    let mut failures = BTreeMap::new();
    let Ok(cli) = runtime.require_cli() else {
        return failures;
    };
    let cli = cli.reporting_transfers_to(observer.clone());
    let repo = request.repo.as_path();
    let background = request.intent.background();
    let (own, parent) = match &request.intent {
        Intent::Sync { .. }
        | Intent::SyncObserved
        | Intent::Resolve { .. }
        | Intent::MergeServiceFiles { .. }
        | Intent::ResolveFile { .. } => (true, true),
        Intent::PublishSpace { .. } | Intent::Push | Intent::Publish => (true, false),
        Intent::RetryParent { .. } => (false, true),
        Intent::AbortMerge
        | Intent::AbortOperation { .. }
        | Intent::FetchStatus
        | Intent::InspectPublication => (false, false),
    };
    // A background operation asks for access only before a transfer.
    let send = async |repository: &Path| -> Option<SendStop> {
        if !request.intent.admitted(repository) {
            return None;
        }
        let queued = unsent(&cli, repository).await.is_some();
        let remote = super::publication::lfs_content_ahead(&cli, repository).await;
        if (!queued && remote.is_none())
            || (background
                && super::version_context::VersionWork::unscoped(
                    host.authorize_repository(repository),
                )
                .await
                .is_err())
        {
            return None;
        }
        if queued && let Resend::Failed(stop) = resend(&cli, repository).await {
            return Some(stop);
        }
        match super::publication::send_lfs_content(&cli, repository, &remote?).await {
            LfsSend::Done => None,
            LfsSend::Failed(stop) => Some(stop),
        }
    };
    if own && let Some(stop) = send(repo).await {
        failures.insert(repo.to_path_buf(), stop);
    }
    if let Some((root, _)) = request.parent.as_ref().filter(|_| parent) {
        // The project publishes with a Space only under its own auto-sync;
        // otherwise it holds every commit that is not a pointer.
        let retry = matches!(request.intent, Intent::RetryParent { .. });
        if (retry || super::policy::effective_user_policy(root).auto_sync)
            && let Some(stop) = send(root).await
        {
            failures.insert(root.clone(), stop);
        }
    }
    failures
}

async fn direct_push_locked(
    host: &dyn GitHost,
    cli: &GitCli,
    repo: &Path,
    publish: bool,
) -> Result<ops::GitStatus, GitError> {
    let result = if publish {
        ops::push_set_upstream(cli, repo).await
    } else {
        ops::push(cli, repo).await
    };
    if let Err(error) = result {
        if !matches!(
            error,
            GitError::PublicationBlocked { .. } | GitError::BranchBlocked { .. }
        ) && !error.is_local_failure()
        {
            host.invalidate_repository_access(cli, repo).await;
        }
        return Err(error);
    }
    host.record_write_evidence(cli, repo).await;
    ops::status(cli, repo).await
}

async fn abort_merge_locked(
    host: &dyn GitHost,
    cli: &GitCli,
    repo: &Path,
) -> Result<ops::GitStatus, GitError> {
    super::version_context::VersionWork::unscoped(host.authorize_repository(repo)).await?;
    let _guard = super::write_guard::acquire(&BTreeSet::from([repo.to_path_buf()]), &[]).await?;
    super::sync::merge_abort(cli, repo).await?;
    ops::status(cli, repo).await
}

/// The abort changes the working copy, so Svode's own source writes wait for
/// it as for the integration step (invariant 9).
async fn abort_operation_locked(
    host: &dyn GitHost,
    cli: &GitCli,
    repo: &Path,
    expected_head: Option<&str>,
) -> Result<ops::GitStatus, GitError> {
    host.authorize_repository(repo).await?;
    let repository = access::local_repository_root(repo)?;
    let _writes = super::write_guard::acquire(&BTreeSet::from([repository]), &[]).await?;
    super::operation_stop::abort(cli, repo, expected_head).await?;
    ops::status(cli, repo).await
}

#[allow(clippy::too_many_arguments)]
async fn sync_locked(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    cli: &GitCli,
    repo: &Path,
    mode: SyncMode,
    step: Step<'_>,
    publish_parent: bool,
    request: &Request,
    parent_evidence: &mut Option<ParentEvidence>,
) -> Result<SyncReport, GitError> {
    let background = mode != SyncMode::Explicit;
    if !request.intent.admitted(repo) {
        return Ok(SyncReport {
            child: SyncResult::NoRemote,
            remote_status: None,
            parent: None,
        });
    }
    if background {
        super::version_context::VersionWork::unscoped(host.authorize_repository(repo)).await?;
    }
    let child = run_repository(runtime, host, cli, repo, step, mode).await?;
    if !matches!(child, SyncResult::Success { .. }) {
        return Ok(SyncReport {
            child,
            remote_status: None,
            parent: None,
        });
    }
    let remote_status = super::readers::sync_status(cli, repo, &child).await;
    // These effects belong to child success even if the parent later fails.
    host.refresh_synced_repository(cli, repo).await;
    let parent = match branch::parent(cli, repo)
        .await
        .map(|parent| parent.filter(|parent| super::version_context::project_contains(parent)))
    {
        Ok(Some(root)) => root,
        Ok(None) => {
            return Ok(SyncReport {
                child,
                remote_status,
                parent: None,
            });
        }
        Err(error) => {
            return Ok(SyncReport {
                child,
                remote_status,
                parent: Some(ParentPublication {
                    repository: repo.parent().unwrap_or(repo).to_string_lossy().into_owned(),
                    pointer: PointerState::Pending,
                    target: String::new(),
                    result: None,
                    error: Some(error.into()),
                    policy_skipped: None,
                    unpublished_commits: None,
                }),
            });
        }
    };
    let expected = match &child {
        SyncResult::Success { published_head, .. } => published_head.clone(),
        _ => unreachable!(),
    };
    let expected_target = request
        .parent
        .as_ref()
        .filter(|(path, _)| path == &parent)
        .and_then(|(_, snapshot)| snapshot.as_ref());
    let (outcome, evidence) = if expected_target.is_some() {
        Box::pin(parent_step_recorded(
            runtime,
            host,
            cli,
            repo,
            &parent,
            &expected,
            background,
            publish_parent,
            expected_target,
            None,
        ))
        .await
    } else {
        (
            ParentPublication {
                repository: parent.to_string_lossy().into_owned(),
                pointer: PointerState::Pending,
                target: String::new(),
                result: None,
                error: Some(super::operations::target_changed(&parent).into()),
                policy_skipped: None,
                unpublished_commits: None,
            },
            None,
        )
    };
    *parent_evidence = evidence;
    let report = SyncReport {
        child,
        remote_status,
        parent: Some(outcome),
    };
    host.publish_publication(repo, &expected, report.parent.as_ref());
    Ok(report)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveReport {
    #[serde(flatten)]
    pub status: ops::GitStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<ParentPublication>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicationStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) inspection_error: Option<SharedError>,
    pub(crate) child_head: String,
    pub(crate) child: &'static str,
    pub(crate) parent: ParentPublication,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn parent_step(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    cli: &GitCli,
    repo: &Path,
    parent: &Path,
    expected: &str,
    background: bool,
    publish: bool,
) -> ParentPublication {
    Box::pin(parent_step_recorded(
        runtime, host, cli, repo, parent, expected, background, publish, None, None,
    ))
    .await
    .0
}

#[allow(clippy::too_many_arguments)]
async fn parent_step_recorded(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    cli: &GitCli,
    repo: &Path,
    parent: &Path,
    expected: &str,
    background: bool,
    publish: bool,
    expected_target: Option<&Snapshot>,
    retry_target: Option<&str>,
) -> (ParentPublication, Option<ParentEvidence>) {
    let parent_lock = runtime.get_lock(parent).await;
    let _parent_guard = parent_lock.lock().await;
    if publish {
        host.publish_sync_state(parent, true, background, None, None);
    }
    let before = Snapshot::read(cli, parent).await;
    let mut permission = match &before {
        Ok(before) if expected_target.is_none_or(|expected| before.target == expected.target) => {
            super::version_context::VersionWork::unscoped(host.authorize_repository(parent)).await
        }
        _ => Err(super::operations::target_changed(parent)),
    };
    if let Some(target) = retry_target {
        if let Err(error) = validate_parent_target(cli, repo, expected, parent, target).await {
            permission = Err(error);
        }
    }
    // A retry is addressed to the project; only a Space sync holds its unrelated commits.
    let space_sync = publish && !background && retry_target.is_none();
    let outcome = Box::pin(parent_step_locked_runtime(
        Some(runtime),
        cli,
        repo,
        parent,
        expected,
        background,
        publish,
        permission,
        space_sync,
    ))
    .await;
    if matches!(outcome.result, Some(SyncResult::Success { .. })) {
        host.refresh_synced_repository(cli, parent).await;
    } else if matches!(outcome.result, Some(SyncResult::AuthRequired { .. }))
        || outcome.error.as_ref().is_some_and(|error| {
            !matches!(
                &**error,
                GitError::RepositoryAccessDenied { .. }
                    | GitError::BranchBlocked { .. }
                    | GitError::PublicationBlocked { .. }
                    | GitError::PullBlocked { .. }
            ) && !error.is_local_failure()
        })
    {
        host.invalidate_repository_access(cli, parent).await;
    }
    let remote_status = match &outcome.result {
        Some(result) => super::readers::sync_status(cli, parent, result).await,
        None => None,
    };
    let evidence = match (&outcome.result, before) {
        (Some(result @ SyncResult::Success { published_head, .. }), Ok(before)) => {
            Snapshot::read(cli, parent)
                .await
                .ok()
                .map(|after| ParentEvidence {
                    remote_status: if after.publication_covers(&before, published_head) {
                        remote_status
                    } else {
                        None
                    },
                    repo: parent.to_path_buf(),
                    before,
                    after,
                    result: result.clone(),
                    background,
                })
        }
        _ => None,
    };
    if publish {
        let report = outcome.result.as_ref().map(|result| SyncReport {
            child: result.clone(),
            parent: None,
            remote_status: evidence.as_ref().and_then(|e| e.remote_status.clone()),
        });
        host.publish_sync_state(
            parent,
            false,
            background,
            report.as_ref(),
            outcome.error.as_ref(),
        );
    }
    (outcome, evidence)
}

#[allow(clippy::too_many_arguments)]
pub async fn parent_step_locked(
    cli: &GitCli,
    repo: &Path,
    parent: &Path,
    expected: &str,
    background: bool,
    publish: bool,
    permission: Result<(), GitError>,
    space_sync: bool,
) -> ParentPublication {
    Box::pin(parent_step_locked_runtime(
        None, cli, repo, parent, expected, background, publish, permission, space_sync,
    ))
    .await
}

#[allow(clippy::too_many_arguments)]
async fn parent_step_locked_runtime(
    runtime: Option<&GitRuntime>,
    cli: &GitCli,
    repo: &Path,
    parent: &Path,
    expected: &str,
    background: bool,
    publish: bool,
    permission: Result<(), GitError>,
    space_sync: bool,
) -> ParentPublication {
    let target = publication_target(cli, repo, parent).await;
    let transport = super::operations::read_transport(cli, parent).await;
    let mut outcome = ParentPublication {
        repository: parent.to_string_lossy().into_owned(),
        pointer: PointerState::Pending,
        target: target.as_ref().cloned().unwrap_or_default(),
        result: None,
        error: None,
        policy_skipped: None,
        unpublished_commits: None,
    };
    if let Ok(path) =
        crate::git::path::repo_relative_from_base(&parent, repo, crate::git::path::RootMode::Reject)
    {
        if let Ok(Some(pointer)) =
            super::published_pointer::recorded(cli, parent, "HEAD", &path).await
        {
            if pointer == expected {
                outcome.pointer = PointerState::Local;
            } else {
                // The pointer moves only forward; a Space behind it is not an error.
                match super::published_pointer::contains(cli, repo, &pointer, expected).await {
                    Ok(true) => {}
                    Ok(false) => {
                        outcome.pointer = PointerState::Newer;
                        return outcome;
                    }
                    Err(error) => {
                        outcome.error = Some(error.into());
                        return outcome;
                    }
                }
            }
        }
    }
    let policy = super::policy::effective_user_policy(parent);
    if background && publish && !policy.auto_sync {
        outcome.policy_skipped = Some(true);
        return outcome;
    }
    let result = Box::pin(async {
        permission?;
        target?;
        if ops::current_branch(cli, parent).await? == "HEAD" {
            return Err(GitError::BranchBlocked {
                reason: super::branch::BranchBlockReason::RootDetached,
            });
        }
        if ops::repository_head_oid(&cli, repo).await? != expected {
            return Err(GitError::PublicationBlocked {
                repository: parent.to_string_lossy().into_owned(),
                reason: super::publication::PublicationBlockReason::TargetChanged,
            });
        }
        let path = crate::git::path::repo_relative_from_base(
            &parent,
            repo,
            crate::git::path::RootMode::Reject,
        )?;
        let pointer_pending = !matches!(outcome.pointer, PointerState::Local);
        let work = if pointer_pending && let Some(runtime) = runtime {
            runtime
                .pending()
                .work_for_paths(parent, std::slice::from_ref(&path))
                .await?
        } else {
            super::version_context::VersionWork::current()
        };
        if pointer_pending {
            let write = Box::pin(async {
                if let Some(runtime) = runtime {
                    runtime.record_pending_system(parent, parent, std::slice::from_ref(&path));
                }
                if !background || policy.auto_commit_structural {
                    super::published_pointer::commit(cli, parent, repo, expected).await?;
                }
                if let Some(runtime) = runtime {
                    let before = runtime.pending().watermark();
                    if let Ok(status) = ops::full_status(cli, parent).await {
                        runtime.pending().settle_clean(
                            parent,
                            &status
                                .files
                                .into_iter()
                                .map(|file| file.path)
                                .collect::<Vec<_>>(),
                            before,
                        );
                    }
                }
                Ok::<(), GitError>(())
            });
            match &work {
                Some(work) => work.scope(write).await?,
                None => write.await?,
            }
        }
        // Release the settled pointer owner before admitting a distinct
        // root integration. Any still-pending registrations keep their claim.
        drop(work);
        // A pre-existing local pointer is allowed even when structural auto-commit is off.
        let pointer = cli
            .exec(&parent, &["rev-parse", &format!("HEAD:{path}")])
            .await?;
        if pointer.exit_code == 0 && pointer.stdout.trim() == expected {
            outcome.pointer = PointerState::Local;
        }
        if !publish {
            return Ok(());
        }
        if space_sync && !policy.auto_sync {
            if let Some(count) = unrelated_commits(cli, parent).await? {
                outcome.unpublished_commits = Some(count);
                return Ok(());
            }
        }
        super::sync::validate_transport(cli, parent, &transport?).await?;
        let integrate = Box::pin(async {
            if let Some(runtime) = runtime {
                runtime
                    .merges
                    .run(
                        runtime,
                        cli,
                        parent,
                        super::merge_work::MergeAction::Sync,
                        Box::pin(super::sync::sync_with(
                            cli,
                            parent,
                            SyncMode::of(background),
                        )),
                    )
                    .await
            } else {
                Box::pin(super::sync::sync_with(
                    cli,
                    parent,
                    SyncMode::of(background),
                ))
                .await
            }
        });
        // The older derived pointer may belong to another accepted Work.
        // A new root integration is a separate step of the current sync.
        let root_result = integrate.await?;
        let root_result = with_unsent(cli, parent, root_result).await;
        if let SyncResult::Success { published_head, .. } = &root_result {
            let pointer = cli
                .exec(&parent, &["rev-parse", &format!("{published_head}:{path}")])
                .await?;
            outcome.pointer = if pointer.exit_code == 0 && pointer.stdout.trim() == expected {
                PointerState::Published
            } else {
                PointerState::Pending
            };
        }
        outcome.result = Some(root_result);
        Ok::<_, GitError>(())
    })
    .await;
    if let Err(error) = result {
        outcome.error = Some(error.into());
    }
    outcome
}

/// Counts the project commits an explicit Space sync must not publish while
/// project auto-sync is off: the non-merge commits absent from the tracking
/// ref, unless each only moves Space gitlinks. A branch without upstream is
/// always held. Local only, with no remote access.
async fn unrelated_commits(cli: &GitCli, parent: &Path) -> Result<Option<usize>, GitError> {
    let upstream = cli
        .exec(parent, &["rev-parse", "--verify", "--quiet", "@{upstream}"])
        .await?;
    let tracked = upstream.exit_code == 0;
    let mut args = vec![
        "log",
        "--no-merges",
        "--no-renames",
        "--ignore-submodules=none",
        "--raw",
        "--no-abbrev",
        "--format=%x01",
        "HEAD",
        "--not",
    ];
    args.push(if tracked { "@{upstream}" } else { "--remotes" });
    let out = cli.exec(parent, &args).await?;
    if out.exit_code != 0 {
        return Err(GitError::GitCommandFailed(
            "Cannot read unpublished project commits".into(),
        ));
    }
    let commits = out.stdout.split('\u{1}').skip(1).collect::<Vec<_>>();
    let pointers_only = commits.iter().all(|commit| {
        let mut changes = commit
            .lines()
            .filter(|line| line.starts_with(':'))
            .peekable();
        changes.peek().is_some()
            && changes.all(|line| {
                line[1..]
                    .split(' ')
                    .take(2)
                    .all(|mode| mode == "160000" || mode == "000000")
            })
    });
    Ok((!tracked || !pointers_only).then_some(commits.len()))
}

pub async fn fetch_status(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    path: &Path,
) -> Result<ops::GitStatus, SharedError> {
    let Output::Status(mut status) = request(runtime, host, path, Intent::FetchStatus).await?
    else {
        unreachable!("status reader result")
    };
    let cli = runtime.require_cli()?;
    let repository = access::resolve_repository(&cli, path).await?;
    status.repository = Some(repository.to_string_lossy().into_owned());
    if std::fs::canonicalize(path).map_err(GitError::from)? == repository {
        return Ok(status);
    }
    let lock = runtime.get_lock(&repository).await;
    let _guard = lock.lock().await;
    let mut status = ops::status_with_remote_counts(&cli, path).await?;
    status.repository = Some(repository.to_string_lossy().into_owned());
    Ok(status)
}

pub async fn inspect(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    repo: &Path,
) -> Result<Option<PublicationStatus>, SharedError> {
    let Output::Inspection(read) = request(runtime, host, repo, Intent::InspectPublication).await?
    else {
        unreachable!("publication reader result")
    };
    Ok(read.status)
}

async fn inspect_reader(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    cli: &GitCli,
    repo: &Path,
    previous: Option<&Completion>,
    current: &Snapshot,
) -> Result<super::readers::PublicationRead, GitError> {
    let Some(parent) = branch::parent(cli, repo)
        .await?
        .filter(|parent| super::version_context::project_contains(parent))
    else {
        return Ok(super::readers::PublicationRead {
            status: None,
            parent: None,
        });
    };
    let lock = runtime.get_lock(&parent).await;
    let _guard = lock.lock().await;
    let permission =
        super::version_context::VersionWork::unscoped(host.authorize_repository(&parent)).await;
    super::readers::inspect(cli, repo, &parent, previous, current, permission).await
}

pub async fn retry_parent(
    runtime: &Arc<GitRuntime>,
    host: &Arc<dyn GitHost>,
    repo: &Path,
    expected: &str,
    expected_parent: &Path,
    expected_target: &str,
) -> Result<PublicationStatus, SharedError> {
    match request(
        runtime,
        host,
        repo,
        Intent::RetryParent {
            head: expected.into(),
            parent: expected_parent.into(),
            target: expected_target.into(),
        },
    )
    .await?
    {
        Output::Parent(report) => Ok(report),
        _ => unreachable!("parent retry returned a different intent"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn retry_parent_locked(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    cli: &GitCli,
    repo: &Path,
    expected: &str,
    expected_parent: &Path,
    expected_target: &str,
    parent_evidence: &mut Option<ParentEvidence>,
) -> Result<PublicationStatus, GitError> {
    validate_parent_target(cli, repo, expected, expected_parent, expected_target).await?;
    if !super::publication::head_is_published(cli, repo, expected).await? {
        let path = crate::git::path::repo_relative_from_base(
            &std::fs::canonicalize(expected_parent)?,
            &std::fs::canonicalize(repo)?,
            crate::git::path::RootMode::Reject,
        )?;
        return Err(GitError::PublicationBlocked {
            repository: expected_parent.to_string_lossy().into_owned(),
            reason: super::publication::PublicationBlockReason::Spaces {
                spaces: vec![super::publication::BlockedSpace {
                    path,
                    class: super::publication::SpaceBlockClass::LocalCommits,
                }],
            },
        });
    }
    let (outcome, evidence) = Box::pin(parent_step_recorded(
        runtime,
        host,
        cli,
        repo,
        expected_parent,
        expected,
        false,
        true,
        None,
        Some(expected_target),
    ))
    .await;
    *parent_evidence = evidence;
    Ok(PublicationStatus {
        inspection_error: None,
        child_head: expected.into(),
        child: "published",
        parent: outcome,
    })
}

/// What a sync operation does in its own repository before the parent step.
#[derive(Clone, Copy)]
enum Step<'a> {
    Sync,
    /// Continue a merge with the paths the user resolved.
    Resolve(&'a [String]),
    /// Merge the conflicted service files by the rule set, then continue.
    MergeServiceFiles(Option<&'a [String]>),
    /// Resolve one conflicted text file, then continue.
    ResolveFile(&'a str, &'a super::conflict_file::FileResolution),
}

/// A successful sync of `repo` that leaves LFS content to send names it:
/// it succeeded with a warning (DF-377 R3).
async fn with_unsent(cli: &GitCli, repo: &Path, mut result: SyncResult) -> SyncResult {
    if let SyncResult::Success { unsent, .. } = &mut result {
        *unsent = crate::storage::lfs_unsent::unsent(cli, repo).await;
    }
    result
}

async fn run_repository(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    cli: &GitCli,
    repo: &Path,
    step: Step<'_>,
    mode: SyncMode,
) -> Result<SyncResult, GitError> {
    let action = if matches!(step, Step::Sync) {
        super::merge_work::MergeAction::Sync
    } else {
        super::merge_work::MergeAction::Resolve
    };
    if action == super::merge_work::MergeAction::Resolve {
        super::version_context::VersionWork::unscoped(host.authorize_repository(repo)).await?;
    }
    let result = runtime
        .merges
        .run(
            runtime,
            cli,
            repo,
            action,
            Box::pin(async {
                match step {
                    Step::Resolve(paths) => {
                        super::sync::resolve_and_continue(cli, repo, paths).await
                    }
                    Step::MergeServiceFiles(only) => {
                        super::sync::merge_service_files(cli, repo, only).await
                    }
                    Step::ResolveFile(path, resolution) => {
                        super::conflict_file::resolve(cli, repo, path, resolution).await
                    }
                    Step::Sync => Box::pin(super::sync::sync_with(cli, repo, mode)).await,
                }
            }),
        )
        .await;
    let result = match result {
        Ok(result) => Ok(with_unsent(cli, repo, result).await),
        error => error,
    };
    let invalidate = match &result {
        Ok(SyncResult::AuthRequired { .. }) => true,
        Err(
            GitError::BranchBlocked { .. }
            | GitError::PublicationBlocked { .. }
            | GitError::PullBlocked { .. },
        ) => false,
        // The file system or another Git process of this device says
        // nothing about access to the remote.
        Err(error) => !error.is_local_failure(),
        _ => false,
    };
    if invalidate {
        host.invalidate_repository_access(cli, repo).await;
    }
    result
}

pub async fn publication_target(
    cli: &GitCli,
    repo: &Path,
    parent: &Path,
) -> Result<String, GitError> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for path in [repo, parent] {
        let config = cli
            .exec(
                path,
                &[
                    "config",
                    "--null",
                    "--get-regexp",
                    "^(remote\\.|branch\\.|push\\.)",
                ],
            )
            .await?;
        if config.exit_code > 1 {
            return Err(GitError::GitCommandFailed(
                "Cannot inspect publication target".into(),
            ));
        }
        hash.update(config.stdout.as_bytes());
        hash.update([0]);
    }
    hash.update(std::fs::read(parent.join(".gitmodules"))?);
    Ok(format!("{:x}", hash.finalize()))
}

pub async fn validate_parent_target(
    cli: &GitCli,
    repo: &Path,
    expected: &str,
    expected_parent: &Path,
    expected_target: &str,
) -> Result<(), GitError> {
    let parent = branch::parent(cli, repo).await?;
    let canonical_parent = std::fs::canonicalize(expected_parent)?;
    if parent.as_deref() != Some(canonical_parent.as_path())
        || ops::repository_head_oid(cli, repo).await? != expected
    {
        return Err(GitError::PublicationBlocked {
            repository: repo.to_string_lossy().into_owned(),
            reason: super::publication::PublicationBlockReason::TargetChanged,
        });
    }
    if publication_target(cli, repo, expected_parent).await? != expected_target {
        return Err(GitError::PublicationBlocked {
            repository: expected_parent.to_string_lossy().into_owned(),
            reason: super::publication::PublicationBlockReason::TargetChanged,
        });
    }
    Ok(())
}
