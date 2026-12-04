//! The creation commit of a Space (Stage 11 05 «Коммиты создания»).
//!
//! Creating a Space never commits. A Space whose `SpaceRef` the working
//! config of its Project registers but the committed config does not waits
//! for its creation commit: Desktop makes it where structural commits are on
//! for the Project repository, with exactly the creation paths the type and
//! folder of the `SpaceRef` give and the message `Add <type> space <folder>`.
//! Until it lands, no version takes those paths, nor any path inside the
//! folder of an Inline Space: a closing of the Project groups makes the
//! creation commit first.

use std::collections::{BTreeSet, HashSet};

use super::version_context::{AuthorSource, VersionWork};
use std::path::Path;

use super::GitError;
use super::cli::GitCli;
use super::host::GitHost;
use super::path::normalize_space_folder;
use super::state::GitRuntime;
use super::{access, autocommit, ops, policy, staging, versions, write_guard};
use crate::space_config;
use crate::storage::config::SpaceGitType;

const CONFIG: &str = ".svode/config.json";

/// A Space of a Project whose creation is not committed yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCreation {
    pub id: String,
    pub folder: String,
    pub git_type: SpaceGitType,
    paths: Vec<String>,
}

impl PendingCreation {
    /// The Project-relative paths of the creation commit.
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// The message of the creation commit, as Desktop always wrote it.
    pub fn message(&self) -> String {
        creation_message(self.git_type, &self.folder)
    }

    /// Whether a version must leave the Project-relative `path` to this
    /// creation: one of its paths, or any path inside an Inline Space.
    pub fn holds(&self, path: &str) -> bool {
        let path = path.trim_end_matches('/');
        self.paths.iter().any(|own| own == path)
            || (self.git_type == SpaceGitType::Inline
                && (path == self.folder
                    || path
                        .strip_prefix(&self.folder)
                        .is_some_and(|rest| rest.starts_with('/'))))
    }
}

/// `Add <type> space <folder>`.
pub fn creation_message(git_type: SpaceGitType, folder: &str) -> String {
    let label = match git_type {
        SpaceGitType::Inline => "inline",
        SpaceGitType::Independent => "independent",
        SpaceGitType::Submodule => "submodule",
    };
    format!("Add {label} space {folder}")
}

/// The Project-relative creation paths of a Space by its type and folder
/// (05 «Git-эффекты по типу»): the Project config with its `SpaceRef` and the
/// ignore or submodule file of its type; an Inline Space adds its shared
/// scaffold files, never the device-local ones.
pub fn creation_paths(git_type: SpaceGitType, folder: &str) -> Vec<String> {
    match git_type {
        SpaceGitType::Inline => vec![
            CONFIG.to_string(),
            ".gitignore".to_string(),
            format!("{folder}/{CONFIG}"),
            format!("{folder}/README.md"),
        ],
        SpaceGitType::Independent => vec![CONFIG.to_string(), ".gitignore".to_string()],
        SpaceGitType::Submodule => vec![CONFIG.to_string(), ".gitmodules".to_string()],
    }
}

/// The Spaces of `project` whose `SpaceRef` its working config registers
/// but its committed config does not. Nothing is pending in a Project
/// without a repository, with a config that cannot be read or with a
/// committed config that cannot be read: what was committed is unknown.
pub async fn pending(cli: &GitCli, project: &Path) -> Result<Vec<PendingCreation>, GitError> {
    Ok(scan_pending(cli, project).await?.unwrap_or_default())
}

// An unreadable config is not evidence that a retained creation landed.
async fn scan_pending(
    cli: &GitCli,
    project: &Path,
) -> Result<Option<Vec<PendingCreation>>, GitError> {
    if project.join(".git").symlink_metadata().is_err() {
        return Ok(None);
    }
    let Ok(working) = space_config::read(project) else {
        return Ok(None);
    };
    let refs = working.spaces.unwrap_or_default();
    if refs.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let committed = cli
        .exec_redacted(project, &["show", &format!("HEAD:{CONFIG}")])
        .await?;
    let committed_ids = if committed.exit_code == 0 {
        match space_config::parse(committed.stdout.as_bytes()) {
            Ok(config) => config
                .spaces
                .unwrap_or_default()
                .into_iter()
                .map(|entry| entry.id)
                .collect::<BTreeSet<_>>(),
            Err(_) => return Ok(None),
        }
    } else {
        BTreeSet::new()
    };
    let mut pending = Vec::new();
    for entry in refs {
        if committed_ids.contains(&entry.id) {
            continue;
        }
        let Ok(folder) = normalize_space_folder(&entry.path) else {
            continue;
        };
        let git_type = ops::detect_space_git_type(cli, project, &project.join(&folder)).await?;
        pending.push(PendingCreation {
            id: entry.id,
            paths: creation_paths(git_type, &folder),
            folder,
            git_type,
        });
    }
    Ok(Some(pending))
}

/// Make the pending creation commits of `project` where structural commits
/// are on for it: one commit per Space, with only its creation paths, in the
/// order of its config. Other staged and unstaged changes stay as they are.
/// A refused commit leaves the created files for the next attempt.
pub async fn commit_pending(
    runtime: &GitRuntime,
    host: &dyn GitHost,
    project: &Path,
) -> Result<usize, GitError> {
    if project.join(".git").symlink_metadata().is_err()
        || !policy::effective_user_policy(project).auto_commit_structural
    {
        return Ok(0);
    }
    let cli = runtime.require_cli()?;
    let lock = runtime.get_lock(project).await;
    let _guard = lock.lock().await;
    let repository = access::local_repository_root(project)?;
    // A writer of another process may be creating a Space right now.
    let _writes = write_guard::acquire(&BTreeSet::from([repository]), &[]).await?;
    commit_pending_locked(runtime, &cli, host, project).await
}

/// [`commit_pending`] for a caller that holds the repository lock and its
/// write guard.
pub(crate) async fn commit_pending_locked(
    runtime: &GitRuntime,
    cli: &GitCli,
    host: &dyn GitHost,
    project: &Path,
) -> Result<usize, GitError> {
    if !policy::effective_user_policy(project).auto_commit_structural {
        return Ok(0);
    }
    let Some(pending) = scan_pending(cli, project).await? else {
        return Ok(0);
    };
    let registrations = runtime.pending();
    registrations.retain_creations(
        project,
        &pending
            .iter()
            .map(|creation| creation.id.clone())
            .collect::<HashSet<_>>(),
    );
    if pending.is_empty() {
        return Ok(0);
    }
    let active = runtime.version_authority_active()
        || pending
            .iter()
            .any(|creation| registrations.creation_work(project, &creation.id).is_some());
    let fallback = active.then(|| runtime.version_work(AuthorSource::GitConfig));
    let works = pending
        .iter()
        .map(|creation| {
            registrations
                .creation_work(project, &creation.id)
                .or_else(|| fallback.clone())
        })
        .collect::<Vec<_>>();
    // Every creation writes the same Project config. The first commit can
    // carry several SpaceRefs, so mixed author claims cannot be split.
    let mut first: Option<VersionWork> = None;
    for (creation, work) in pending.iter().zip(&works) {
        if let Some(work) = work {
            work.recover_for_closing(project).await?;
            work.admit_repository_paths(project, creation.paths())
                .await?;
            if let Some(first) = &first {
                if !first.compatible(work, project).await? {
                    return Err(GitError::VersionAuthorConflict);
                }
            } else {
                first = Some(work.clone());
            }
        }
    }
    let mut commits = 0;
    for (creation, work) in pending.iter().zip(&works) {
        let paths = staging::recorded(cli, project, creation.paths.clone()).await?;
        let message = creation.message();
        let commit = async {
            host.authorize_repository(project).await?;
            versions::commit_exact(cli, project, &paths, &message).await
        };
        let committed = match work {
            Some(work) => work.scope(commit).await?,
            None => commit.await?,
        };
        if committed {
            commits += 1;
            host.publish_commit(project, project);
        }
    }
    if let Some(remaining) = scan_pending(cli, project).await? {
        registrations.retain_creations(
            project,
            &remaining.into_iter().map(|creation| creation.id).collect(),
        );
    }
    let before = registrations.watermark();
    if let Ok(status) = ops::full_status(cli, project).await {
        registrations.settle_clean(
            project,
            &status
                .files
                .into_iter()
                .map(|file| file.path)
                .collect::<Vec<_>>(),
            before,
        );
    }
    if commits > 0 {
        autocommit::schedule_auto_sync(host, project);
    }
    Ok(commits)
}

/// Work already registered by a creation, in the existing manual-save
/// grouping. No new synthetic structural operation or message is created.
pub(crate) async fn manual_registrations(
    runtime: &GitRuntime,
    cli: &GitCli,
    project: &Path,
) -> Result<Vec<versions::PendingOperation>, GitError> {
    let registrations = runtime.pending();
    let Some(pending) = scan_pending(cli, project).await? else {
        return Ok(Vec::new());
    };
    registrations.retain_creations(
        project,
        &pending.iter().map(|creation| creation.id.clone()).collect(),
    );
    Ok(pending
        .into_iter()
        .filter_map(|creation| {
            let work = registrations.creation_work(project, &creation.id)?;
            Some(versions::PendingOperation {
                work: Some(work),
                id: None,
                op: None,
                relocation: None,
                created: None,
                paths: creation.paths,
            })
        })
        .collect())
}

pub(crate) async fn settle_manual(
    runtime: &GitRuntime,
    cli: &GitCli,
    project: &Path,
) -> Result<(), GitError> {
    let Some(pending) = scan_pending(cli, project).await? else {
        return Ok(());
    };
    runtime.pending().retain_creations(
        project,
        &pending.into_iter().map(|creation| creation.id).collect(),
    );
    Ok(())
}
