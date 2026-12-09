use std::path::{Path, PathBuf};

use serde::Serialize;

use super::GitError;
use super::cli::GitCli;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BranchBlockReason {
    Configuration,
    RootDetached,
    RemoteUnavailable,
    MissingBranch,
    LocalChanges,
    OperationInProgress,
    LocalHistory,
    IncompatibleBranch,
    CheckoutFailed,
}

fn blocked(reason: BranchBlockReason) -> GitError {
    GitError::BranchBlocked { reason }
}

async fn checked(cli: &GitCli, repo: &Path, args: &[&str]) -> Result<String, GitError> {
    let out = cli.exec(repo, args).await?;
    if out.exit_code != 0 {
        return Err(blocked(BranchBlockReason::Configuration));
    }
    Ok(out.stdout.trim_end_matches(['\n', '\r']).to_string())
}

async fn config(cli: &GitCli, repo: &Path, key: &str) -> Result<Option<String>, GitError> {
    let out = cli.exec(repo, &["config", "--get", key]).await?;
    match out.exit_code {
        0 => Ok(Some(out.stdout.trim_end().to_string())),
        1 => Ok(None),
        _ => Err(blocked(BranchBlockReason::Configuration)),
    }
}

async fn module_branch(
    cli: &GitCli,
    root: &Path,
    child: &Path,
) -> Result<Option<String>, GitError> {
    let path =
        crate::git::path::repo_relative_from_base(root, child, crate::git::path::RootMode::Reject)?;
    let out = cli
        .exec(
            root,
            &[
                "config",
                "-z",
                "-f",
                ".gitmodules",
                "--get-regexp",
                "^submodule\\..*\\.path$",
            ],
        )
        .await?;
    if out.exit_code != 0 {
        return Err(blocked(BranchBlockReason::Configuration));
    }
    let names: Vec<_> = out
        .stdout
        .split('\0')
        .filter_map(|record| {
            let (key, value) = record.split_once('\n')?;
            (value == path).then(|| key.strip_suffix(".path")).flatten()
        })
        .collect();
    if names.len() != 1 {
        return Err(blocked(BranchBlockReason::Configuration));
    }
    let out = cli
        .exec(
            root,
            &[
                "config",
                "-f",
                ".gitmodules",
                "--get",
                &format!("{}.branch", names[0]),
            ],
        )
        .await?;
    match out.exit_code {
        0 => Ok(Some(out.stdout.trim_end().to_string())),
        1 => Ok(None),
        _ => Err(blocked(BranchBlockReason::Configuration)),
    }
}

/// Discover old-form and absorbed direct submodules through Git and exact paths.
pub async fn parent(cli: &GitCli, repo: &Path) -> Result<Option<PathBuf>, GitError> {
    let Some(directory) = repo.parent() else {
        return Ok(None);
    };
    let out = cli
        .exec(directory, &["rev-parse", "--show-toplevel"])
        .await?;
    if out.exit_code != 0 {
        return Ok(None);
    }
    let root = PathBuf::from(out.stdout.trim_end());
    let root = std::fs::canonicalize(root)?;
    let repo = std::fs::canonicalize(repo)?;
    if root == repo || !repo.starts_with(&root) {
        return Ok(None);
    }
    let relative = crate::git::path::repo_relative_from_base(
        &root,
        &repo,
        crate::git::path::RootMode::Reject,
    )?;
    if super::ops::list_submodules(cli, &root)
        .await?
        .iter()
        .any(|item| item.path == relative)
    {
        Ok(Some(root))
    } else {
        Ok(None)
    }
}

pub async fn prepare_existing(cli: &GitCli, repo: &Path) -> Result<(), GitError> {
    if let Some(root) = parent(cli, repo).await? {
        prepare(cli, &root, &std::fs::canonicalize(repo)?, false).await?;
    }
    Ok(())
}

/// Caller holds the child repository lock. Refuse before any index/worktree write.
pub async fn prepare(
    cli: &GitCli,
    root: &Path,
    child: &Path,
    materializing: bool,
) -> Result<(), GitError> {
    let attached = cli
        .exec(child, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await?;
    let branch = (attached.exit_code == 0).then(|| attached.stdout.trim_end().to_string());
    let origin = super::ops::get_remote(cli, child).await?;
    if let Some(branch) = &branch {
        // Locally created submodules retain their existing offline save workflow.
        if !materializing && origin.is_none() {
            return Ok(());
        }
        let remote = config(cli, child, &format!("branch.{branch}.remote")).await?;
        let merge = config(cli, child, &format!("branch.{branch}.merge")).await?;
        if !materializing
            && remote.as_deref() == Some("origin")
            && merge
                .as_deref()
                .is_some_and(|value| value.starts_with("refs/heads/"))
        {
            let upstream = cli
                .exec(child, &["rev-parse", "--verify", "@{upstream}"])
                .await?;
            if upstream.exit_code == 0 {
                return Ok(());
            }
        }
    }
    if branch.is_none() {
        ensure_no_operation(cli, child).await?;
        let status = checked(
            cli,
            child,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
        )
        .await?;
        if !status.is_empty() {
            return Err(blocked(BranchBlockReason::LocalChanges));
        }
    }
    let configured = module_branch(cli, root, child).await?;
    let expected = match configured.as_deref() {
        Some(".") => {
            let out = cli
                .exec(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
                .await?;
            if out.exit_code != 0 {
                return Err(blocked(BranchBlockReason::RootDetached));
            }
            out.stdout.trim_end().to_string()
        }
        Some(name) => name.to_string(),
        None => {
            let out = cli
                .exec(child, &["ls-remote", "--symref", "origin", "HEAD"])
                .await?;
            if out.exit_code != 0 {
                return Err(blocked(BranchBlockReason::RemoteUnavailable));
            }
            out.stdout
                .lines()
                .find_map(|line| {
                    line.strip_prefix("ref: refs/heads/")
                        .and_then(|s| s.strip_suffix("\tHEAD"))
                })
                .ok_or_else(|| blocked(BranchBlockReason::MissingBranch))?
                .to_string()
        }
    };
    if cli
        .exec(child, &["check-ref-format", "--branch", &expected])
        .await?
        .exit_code
        != 0
    {
        return Err(blocked(BranchBlockReason::Configuration));
    }
    if branch.as_ref().is_some_and(|branch| branch != &expected) {
        return Err(blocked(BranchBlockReason::IncompatibleBranch));
    }
    if let Some(branch) = &branch {
        let remote = config(cli, child, &format!("branch.{branch}.remote")).await?;
        let merge = config(cli, child, &format!("branch.{branch}.merge")).await?;
        if remote.as_deref().is_some_and(|remote| remote != "origin")
            || merge
                .as_deref()
                .is_some_and(|merge| merge != format!("refs/heads/{expected}"))
        {
            return Err(blocked(BranchBlockReason::IncompatibleBranch));
        }
    }
    if origin.is_none() {
        return Err(blocked(BranchBlockReason::RemoteUnavailable));
    }
    let remote_ref = format!("refs/heads/{expected}");
    let refspec = cli
        .exec(child, &["config", "--get-all", "remote.origin.fetch"])
        .await?;
    let expected_refspec = format!("refs/heads/{expected}:refs/remotes/origin/{expected}");
    let mappings: Vec<_> = refspec
        .stdout
        .lines()
        .map(|line| line.strip_prefix('+').unwrap_or(line))
        .collect();
    if refspec.exit_code != 0
        || mappings.len() != 1
        || (mappings[0] != "refs/heads/*:refs/remotes/origin/*" && mappings[0] != expected_refspec)
    {
        return Err(blocked(BranchBlockReason::Configuration));
    }

    let advertised = cli
        .exec(child, &["ls-remote", "--refs", "origin", &remote_ref])
        .await?;
    if advertised.exit_code != 0 {
        return Err(blocked(BranchBlockReason::RemoteUnavailable));
    }
    let oid = advertised
        .stdout
        .lines()
        .find_map(|line| {
            let (oid, name) = line.split_once('\t')?;
            (name == remote_ref).then_some(oid)
        })
        .ok_or_else(|| blocked(BranchBlockReason::MissingBranch))?;
    // Fetch objects only: refusal must preserve all local refs and FETCH_HEAD.
    let fetched = cli
        .exec(
            child,
            &[
                "fetch",
                "--no-recurse-submodules",
                "--no-tags",
                "--no-write-fetch-head",
                "--refmap=",
                "origin",
                &remote_ref,
            ],
        )
        .await?;
    if fetched.exit_code != 0 {
        return Err(blocked(BranchBlockReason::RemoteUnavailable));
    }
    if cli
        .exec(child, &["cat-file", "-e", &format!("{oid}^{{commit}}")])
        .await?
        .exit_code
        != 0
    {
        return Err(blocked(BranchBlockReason::RemoteUnavailable));
    }
    if branch.is_none() {
        if !ancestor(cli, child, "HEAD", oid).await? {
            return Err(blocked(BranchBlockReason::LocalHistory));
        }
        let local_ref = format!("refs/heads/{expected}");
        let local = cli
            .exec(child, &["rev-parse", "--verify", &local_ref])
            .await?;
        let args = if local.exit_code == 0 {
            if !ancestor(cli, child, "HEAD", &local_ref).await?
                || !(ancestor(cli, child, &local_ref, oid).await?
                    || ancestor(cli, child, oid, &local_ref).await?)
            {
                return Err(blocked(BranchBlockReason::IncompatibleBranch));
            }
            vec![
                "checkout",
                "--no-recurse-submodules",
                "--no-overwrite-ignore",
                expected.as_str(),
            ]
        } else {
            vec![
                "checkout",
                "--no-recurse-submodules",
                "--no-overwrite-ignore",
                "-b",
                expected.as_str(),
                oid,
            ]
        };
        let out = cli
            .exec_with_env(child, &args, &[("GIT_LFS_SKIP_SMUDGE", "1")])
            .await?;
        if out.exit_code != 0 {
            return Err(blocked(BranchBlockReason::CheckoutFailed));
        }
    }
    let tracking = format!("refs/remotes/origin/{expected}");
    checked(cli, child, &["update-ref", &tracking, oid]).await?;
    checked(
        cli,
        child,
        &[
            "branch",
            &format!("--set-upstream-to=origin/{expected}"),
            &expected,
        ],
    )
    .await?;
    let actual = checked(cli, child, &["symbolic-ref", "--short", "HEAD"]).await?;
    if actual != expected {
        return Err(blocked(BranchBlockReason::CheckoutFailed));
    }
    Ok(())
}

async fn ancestor(cli: &GitCli, repo: &Path, older: &str, newer: &str) -> Result<bool, GitError> {
    let out = cli
        .exec(repo, &["merge-base", "--is-ancestor", older, newer])
        .await?;
    match out.exit_code {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(blocked(BranchBlockReason::LocalHistory)),
    }
}

pub async fn ensure_no_operation(cli: &GitCli, repo: &Path) -> Result<(), GitError> {
    match operation_in_progress(cli, repo).await? {
        Some(_) => Err(blocked(BranchBlockReason::OperationInProgress)),
        None => Ok(()),
    }
}

/// Unfinished Git operation that only Git or its own recovery can conclude.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GitOperation {
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Sequencer,
}

/// A pseudo-ref such as `CHERRY_PICK_HEAD`, read as a ref. With the reftable
/// backend only `MERGE_HEAD` and `FETCH_HEAD` remain files in `.git`; the
/// others live in the ref store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PseudoRef {
    Present(String),
    Absent,
    /// Git refused the read (no repository or an unusable one).
    Unreadable,
}

pub(crate) async fn read_pseudo_ref(
    cli: &GitCli,
    repo: &Path,
    name: &str,
) -> Result<PseudoRef, GitError> {
    let out = cli
        .exec(repo, &["rev-parse", "-q", "--verify", name])
        .await?;
    Ok(match out.exit_code {
        0 => PseudoRef::Present(out.stdout.trim().to_string()),
        1 => PseudoRef::Absent,
        _ => PseudoRef::Unreadable,
    })
}

/// Recognise the unfinished operation through Git, the same with the `files`
/// and `reftable` ref stores: pseudo-refs as refs, rebase and sequencer state
/// as directories.
pub async fn operation_in_progress(
    cli: &GitCli,
    repo: &Path,
) -> Result<Option<GitOperation>, GitError> {
    let pseudo = |name| async move {
        match read_pseudo_ref(cli, repo, name).await? {
            PseudoRef::Present(_) => Ok(true),
            PseudoRef::Absent => Ok(false),
            PseudoRef::Unreadable => Err(blocked(BranchBlockReason::Configuration)),
        }
    };
    let (directories, merge, pick, revert) = tokio::join!(
        checked(
            cli,
            repo,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "rebase-merge",
                "--git-path",
                "rebase-apply",
                "--git-path",
                "sequencer",
            ],
        ),
        pseudo("MERGE_HEAD"),
        pseudo("CHERRY_PICK_HEAD"),
        pseudo("REVERT_HEAD"),
    );
    let directories = directories?;
    let directory = |index: usize| {
        directories
            .lines()
            .nth(index)
            .is_some_and(|path| Path::new(path).is_dir())
    };
    // A rebase may replay a merge, and a multi-commit pick keeps its sequencer:
    // the most specific operation wins.
    Ok(if directory(0) || directory(1) {
        Some(GitOperation::Rebase)
    } else if merge? {
        Some(GitOperation::Merge)
    } else if pick? {
        Some(GitOperation::CherryPick)
    } else if revert? {
        Some(GitOperation::Revert)
    } else if directory(2) {
        Some(GitOperation::Sequencer)
    } else {
        None
    })
}

/// Require the exact registered stage-zero gitlink, not a directory
/// matching a pathspec, an unmerged index entry, or only a declaration.
pub async fn require_gitlink(
    cli: &GitCli,
    root: &Path,
    child: &Path,
    path: &str,
) -> Result<(), GitError> {
    let relative =
        crate::git::path::repo_relative_from_base(root, child, crate::git::path::RootMode::Reject)?;
    if relative != path {
        return Err(blocked(BranchBlockReason::Configuration));
    }
    module_branch(cli, root, child).await?;
    let out = cli
        .exec(
            root,
            &[
                "--literal-pathspecs",
                "ls-files",
                "--stage",
                "-z",
                "--",
                path,
            ],
        )
        .await?;
    let Some((metadata, entry)) = out
        .stdout
        .strip_suffix('\0')
        .and_then(|s| s.split_once('\t'))
    else {
        return Err(blocked(BranchBlockReason::Configuration));
    };
    let fields: Vec<_> = metadata.split_whitespace().collect();
    if out.exit_code != 0
        || entry != path
        || fields.len() != 3
        || fields[0] != "160000"
        || fields[2] != "0"
    {
        return Err(blocked(BranchBlockReason::Configuration));
    }
    Ok(())
}

/// The native creator retains the original handle around every Git
/// effect; a different directory or symbolic final component must not be adopted.
pub fn require_reserved_directory(
    path: &Path,
    identity: &same_file::Handle,
) -> Result<(), GitError> {
    if !path.symlink_metadata()?.is_dir() || same_file::Handle::from_path(path)? != *identity {
        return Err(GitError::PathNotAccessible(path.display().to_string()));
    }
    Ok(())
}

/// Never repeat `submodule update` over an existing checkout, even after a partial clone.
pub async fn materialize(
    cli: &GitCli,
    root: &Path,
    child: &Path,
    path: &str,
) -> Result<(), GitError> {
    materialize_at(cli, root, child, path, None).await
}

/// A missing registered gitlink uses the same materialization and branch
/// preparation with the exclusive destination retained by its caller.
pub async fn materialize_at(
    cli: &GitCli,
    root: &Path,
    child: &Path,
    path: &str,
    reserved: Option<&same_file::Handle>,
) -> Result<(), GitError> {
    if let Some(identity) = reserved {
        require_gitlink(cli, root, child, path).await?;
        require_reserved_directory(child, identity)?;
        if std::fs::read_dir(child)?.next().is_some() {
            return Err(blocked(BranchBlockReason::Configuration));
        }
    } else {
        module_branch(cli, root, child).await?;
    }
    let initialized = if child.is_dir() {
        let out = cli.exec(child, &["rev-parse", "--show-toplevel"]).await?;
        out.exit_code == 0
            && std::fs::canonicalize(out.stdout.trim_end()).ok()
                == std::fs::canonicalize(child).ok()
    } else {
        false
    };
    // A pre-existing checkout is valid only for ordinary callers.
    // A reserved creator must perform the actual materialization.
    if initialized && reserved.is_some() {
        return Err(blocked(BranchBlockReason::Configuration));
    }
    if !initialized {
        if let Some(identity) = reserved {
            require_reserved_directory(child, identity)?;
            if std::fs::read_dir(child)?.next().is_some() {
                return Err(blocked(BranchBlockReason::Configuration));
            }
        }
        let out = cli
            .exec_with_env(
                root,
                &[
                    "-c",
                    "submodule.recurse=false",
                    "submodule",
                    "update",
                    "--init",
                    "--checkout",
                    "--",
                    path,
                ],
                &[("GIT_LFS_SKIP_SMUDGE", "1")],
            )
            .await?;
        if out.exit_code != 0 {
            return Err(blocked(BranchBlockReason::RemoteUnavailable));
        }
    }
    if let Some(identity) = reserved {
        require_reserved_directory(child, identity)?;
    }
    prepare(cli, root, child, !initialized).await?;
    if let Some(identity) = reserved {
        require_reserved_directory(child, identity)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "branch_tests.rs"]
mod tests;
