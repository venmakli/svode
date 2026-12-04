use std::path::Path;

use super::GitError;
use super::host::GitHost;
use super::state::GitRuntime;
use super::versions::{self, MessageLanguage, PendingOperation};
use super::{ops, path::contained_file};
use crate::{
    git::path::{RootMode, normalize_repo_relative, repo_relative_from_base},
    storage::config::SpaceGitType,
};

/// One explicit user save: a scoped set of paths, its pending structural
/// companions and, for a submodule Space, the parent pointer step. The
/// changes land as one commit per version group (Stage 11 1.G) with
/// messages in `language`.
pub async fn save(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    project: Option<&Path>,
    space: &Path,
    requested: Option<Vec<String>>,
    language: MessageLanguage,
) -> Result<super::flow::SaveReport, GitError> {
    let cli = runtime.require_cli()?;
    let (kind, repo) = match project {
        Some(project) => ops::resolve_target_repo(&cli, project, space).await?,
        None => (SpaceGitType::Independent, space.to_path_buf()),
    };
    let review = super::versions::turns::author_stop(&cli, &repo).await?;
    let root = super::access::local_repository_root(&repo)?;
    if review {
        super::versions::turns::review_allowed(&repo)?;
    }
    let save = Box::pin(save_resolved(
        runtime, host, project, space, requested, language, cli, kind, repo,
    ));
    if review {
        super::version_context::VersionWork::reviewing(&root, save).await
    } else {
        save.await
    }
}

#[allow(clippy::too_many_arguments)]
async fn save_resolved(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    project: Option<&Path>,
    space: &Path,
    requested: Option<Vec<String>>,
    language: MessageLanguage,
    cli: super::cli::GitCli,
    kind: SpaceGitType,
    repo: std::path::PathBuf,
) -> Result<super::flow::SaveReport, GitError> {
    let requested = requested
        .map(|paths| {
            paths
                .into_iter()
                .map(|path| normalize_repo_relative(&path, RootMode::Reject))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    super::local_repair::repair_scope_best_effort(runtime, host, project.unwrap_or(space), space)
        .await;
    let lock = runtime.get_lock(&repo).await;
    let _guard = lock.lock().await;
    super::version_context::VersionWork::unscoped(host.authorize_repository(&repo)).await?;
    super::branch::prepare_existing(&cli, &repo).await?;

    let anchors = requested.as_ref().map(|paths| {
        paths
            .iter()
            .map(|path| space.join(path))
            .collect::<Vec<_>>()
    });
    let mut pending = runtime.pending().begin_save(space, anchors.as_deref());
    let selected = match requested {
        Some(paths) => paths,
        None => ops::full_status(&cli, space)
            .await?
            .files
            .into_iter()
            .filter(|file| !super::policy::contains(&file.path))
            .map(|file| file.path)
            .collect(),
    };
    let mut paths = selected
        .iter()
        .map(|path| repo_relative_from_base(&repo, &space.join(path), RootMode::Reject))
        .collect::<Result<Vec<_>, _>>()?;
    // Only a requested target keeps the unavailable-target refusal; a pending
    // path may be an intermediate location of a relocation chain.
    let mut derived = Vec::new();
    for path in pending.paths() {
        let path = repo_relative_from_base(&repo, &path, RootMode::Reject)?;
        if !paths.contains(&path) && !derived.contains(&path) {
            derived.push(path);
        }
    }
    paths.extend(super::staging::recorded(&cli, &repo, derived).await?);
    for path in &paths {
        contained_file(&repo, path)?;
    }
    let affected = paths.iter().map(|path| repo.join(path)).collect::<Vec<_>>();
    super::version_context::VersionWork::unscoped(host.authorize_paths(affected)).await?;
    let mut operations = pending
        .registrations()
        .map(|(change, paths, work)| PendingOperation::registered(&repo, change, paths, work))
        .collect::<Vec<_>>();
    if runtime.version_authority_active()
        || super::version_context::VersionWork::current().is_some()
    {
        // An Inline Space shares the physical repository. Even an explicit
        // save from its root must honor retained registrations in the
        // other Space whose paths this selection takes.
        let root = super::access::local_repository_root(&repo)?;
        operations.extend(
            runtime
                .pending()
                .peek_under(&repo)
                .into_iter()
                .filter(|registration| {
                    registration.work.is_some()
                        && super::access::local_repository_root(&registration.space)
                            .as_ref()
                            .ok()
                            == Some(&root)
                })
                .map(|registration| {
                    PendingOperation::registered(
                        &repo,
                        registration.change.as_ref(),
                        &registration.paths,
                        registration.work.as_ref(),
                    )
                }),
        );
        operations.extend(super::space_creation::manual_registrations(runtime, &cli, &repo).await?);
    }
    let committed = match versions::commit_grouped(
        &cli,
        &repo,
        &paths,
        &operations,
        language,
        super::version_context::VersionWork::current(),
    )
    .await
    {
        Ok(report) => {
            pending.complete();
            if report.commits > 0 {
                host.publish_commit(space, &repo);
            }
            report.works
        }
        Err(failure) => {
            // Groups that landed keep their commits; the rest stays pending.
            pending.settle(&failure.report.settled);
            if failure.report.commits > 0 {
                host.publish_commit(space, &repo);
                let before = runtime.pending().watermark();
                if let Ok(status) = ops::full_status(&cli, &repo).await {
                    runtime.pending().settle_clean(
                        &repo,
                        &status
                            .files
                            .into_iter()
                            .map(|file| file.path)
                            .collect::<Vec<_>>(),
                        before,
                    );
                }
            }
            return Err(failure.error);
        }
    };
    if !committed.is_empty() {
        host.record_sync_context(&repo, &committed);
        super::autocommit::schedule_auto_sync(host, &repo);
    }
    if runtime.version_authority_active()
        || super::version_context::VersionWork::current().is_some()
    {
        super::space_creation::settle_manual(runtime, &cli, &repo).await?;
        let before = runtime.pending().watermark();
        if let Ok(status) = ops::full_status(&cli, &repo).await {
            runtime.pending().settle_clean(
                &repo,
                &status
                    .files
                    .into_iter()
                    .map(|file| file.path)
                    .collect::<Vec<_>>(),
                before,
            );
        }
    }
    let parent = if let Some(project) = project.filter(|_| kind == SpaceGitType::Submodule) {
        let expected = ops::repository_head_oid(&cli, &repo).await?;
        let work = super::version_context::delivery_work(&committed, project).await?;
        let step =
            super::flow::parent_step(runtime, host, &cli, &repo, project, &expected, false, false);
        Some(match work {
            Some(work) => work.scope(step).await,
            None => step.await,
        })
    } else {
        None
    };
    super::versions::turns::settle_review(&cli, &repo).await?;
    let mut status = ops::status(&cli, space).await?;
    status.repository = Some(
        super::access::local_repository_root(&repo)?
            .to_string_lossy()
            .into_owned(),
    );
    Ok(super::flow::SaveReport { status, parent })
}
