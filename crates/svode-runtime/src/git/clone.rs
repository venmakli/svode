use std::path::Path;
use std::process::Stdio;

use crate::projects::CloneProgress;
use crate::stream::Stream;
use tokio::io::AsyncReadExt;
use tokio::process::{ChildStderr, Command};

use crate::error::AppError;
use svode_core::git::{
    branch,
    cli::{self as git_cli, GitCli},
};

/// Clone a repository and stream Git progress to the calling operation.
/// Only the actual exclusive creation owner may supply a retained native
/// empty destination. Ordinary callers continue to require absence.
pub(crate) async fn clone_with_progress(
    cli: &GitCli,
    progress: Option<&Stream>,
    url: &str,
    target_dir: &Path,
    reserved: Option<&same_file::Handle>,
) -> Result<(), AppError> {
    let target_str = target_dir
        .to_str()
        .ok_or_else(|| AppError::General("Invalid target path".to_string()))?;

    // Fail early: git clone would error out anyway, and this gives us a
    // clean, user-friendly error instead of raw git stderr.
    if let Some(identity) = reserved {
        branch::require_reserved_directory(target_dir, identity)?;
        if std::fs::read_dir(target_dir)?.next().is_some() {
            return Err(AppError::FileAlreadyExists(target_str.to_string()));
        }
    } else if target_dir.exists() {
        return Err(AppError::FileAlreadyExists(target_str.to_string()));
    }

    // Re-build the command manually since we need stdio piping.
    //
    // `GIT_LFS_SKIP_SMUDGE=1` keeps LFS pointers as plain text on clone — the
    // content downloads in the background once the clone is registered
    // (`storage::lfs::download_in_background`). Without this, a missing/wrong
    // LFS credential would fail the entire clone.
    let mut cmd = Command::new(cli.git_path());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    git_cli::configure_process_env(&mut cmd, None).await;
    if let Some(identity) = reserved {
        branch::require_reserved_directory(target_dir, identity)?;
        if std::fs::read_dir(target_dir)?.next().is_some() {
            return Err(AppError::FileAlreadyExists(target_str.to_string()));
        }
    }
    let mut child = cmd
        .args([
            "-c",
            "core.quotePath=false",
            "clone",
            "--progress",
            "--",
            url,
            target_str,
        ])
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AppError::GitCommandFailed(format!("Failed to spawn git: {e}")))?;

    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| AppError::GitCommandFailed("Missing stderr".into()))?;

    let parser = tokio::spawn(read_clone_progress(
        stderr,
        target_str.to_owned(),
        progress.cloned(),
    ));

    let status = child
        .wait()
        .await
        .map_err(|e| AppError::GitCommandFailed(format!("git clone wait failed: {e}")))?;
    let stderr_text = parser.await.unwrap_or_default();

    if !status.success() {
        let trimmed = stderr_text.trim().to_string();
        if svode_core::git::ops::is_git_auth_error(&trimmed) {
            return Err(AppError::GitAuthRequired(
                "Git remote authentication required".into(),
            ));
        }
        return Err(AppError::GitCommandFailed("git clone failed".into()));
    }

    if let Some(identity) = reserved {
        branch::require_reserved_directory(target_dir, identity)?;
    }
    let config_out = cli
        .exec(target_dir, &["config", "core.quotePath", "false"])
        .await?;
    if config_out.exit_code != 0 {
        return Err(AppError::GitCommandFailed(format!(
            "git config core.quotePath failed: {}",
            config_out.stderr.trim()
        )));
    }

    if let Some(identity) = reserved {
        branch::require_reserved_directory(target_dir, identity)?;
    }
    Ok(())
}

/// Run `git submodule add --progress <url> <space_folder>` from the project
/// root while streaming progress to the frontend.
pub async fn submodule_add_with_progress(
    cli: &GitCli,
    progress: Option<&Stream>,
    project_path: &Path,
    url: &str,
    space_folder: &str,
    reserved: Option<&same_file::Handle>,
) -> Result<(), AppError> {
    let target = project_path.join(space_folder);
    if let Some(existing) = svode_core::git::ops::list_submodules(cli, project_path)
        .await?
        .into_iter()
        .find(|item| item.path == space_folder)
    {
        if existing.url.as_deref() != Some(url) {
            return Err(AppError::FileAlreadyExists(target.display().to_string()));
        }
        return Ok(
            branch::materialize_at(cli, project_path, &target, space_folder, reserved).await?,
        );
    }
    // Git refuses submodule add into a pre-created empty directory.
    // Clone into the exact exclusive destination first; Git can then add
    // that local checkout and absorb its gitdir without replacing it.
    if reserved.is_some() {
        clone_with_progress(cli, progress, url, &target, reserved).await?;
    }
    let target_str = project_path
        .join(space_folder)
        .to_str()
        .unwrap_or_default()
        .to_string();

    let mut cmd = Command::new(cli.git_path());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    git_cli::configure_process_env(&mut cmd, Some(project_path)).await;
    if let Some(identity) = reserved {
        branch::require_reserved_directory(&target, identity)?;
    }
    let mut child = cmd
        .args([
            "-c",
            "core.quotePath=false",
            "submodule",
            "add",
            "--progress",
            "--",
            url,
            space_folder,
        ])
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AppError::GitCommandFailed(format!("Failed to spawn git: {e}")))?;

    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| AppError::GitCommandFailed("Missing stderr".into()))?;

    let parser = tokio::spawn(read_clone_progress(stderr, target_str, progress.cloned()));

    let status = child
        .wait()
        .await
        .map_err(|e| AppError::GitCommandFailed(format!("git submodule add wait failed: {e}")))?;
    let stderr_text = parser.await.unwrap_or_default();

    if !status.success() {
        let trimmed = stderr_text.trim().to_string();
        if svode_core::git::ops::is_git_auth_error(&trimmed) {
            return Err(AppError::GitAuthRequired(
                "Git remote authentication required".into(),
            ));
        }
        return Err(AppError::GitCommandFailed(
            "git submodule add failed".into(),
        ));
    }

    let target_dir = project_path.join(space_folder);
    if let Some(identity) = reserved {
        branch::require_reserved_directory(&target_dir, identity)?;
        branch::require_gitlink(cli, project_path, &target_dir, space_folder).await?;
        branch::require_reserved_directory(&target_dir, identity)?;
        let absorbed = cli
            .exec(
                project_path,
                &["submodule", "absorbgitdirs", "--", space_folder],
            )
            .await?;
        if absorbed.exit_code != 0 {
            return Err(AppError::GitCommandFailed(
                "git submodule absorbgitdirs failed".into(),
            ));
        }
        branch::require_reserved_directory(&target_dir, identity)?;
    }
    let config_out = cli
        .exec(&target_dir, &["config", "core.quotePath", "false"])
        .await?;
    if config_out.exit_code != 0 {
        return Err(AppError::GitCommandFailed(format!(
            "git config core.quotePath failed: {}",
            config_out.stderr.trim()
        )));
    }

    if let Some(identity) = reserved {
        branch::require_reserved_directory(&target_dir, identity)?;
    }
    branch::prepare(cli, project_path, &target_dir, true).await?;
    if let Some(identity) = reserved {
        branch::require_reserved_directory(&target_dir, identity)?;
    }
    Ok(())
}

async fn read_clone_progress(
    mut reader: ChildStderr,
    space_path: String,
    progress: Option<Stream>,
) -> String {
    // Byte-level loop: git --progress writes in-place updates terminated
    // with '\r' (no '\n'), so a line-based reader would buffer everything
    // until the final newline. We flush the accumulator on EITHER '\r'
    // or '\n' so each 1% tick reaches the frontend immediately.
    let mut chunk = [0u8; 256];
    let mut line = Vec::<u8>::new();
    let mut collected_stderr = String::new();
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        for &byte in &chunk[..n] {
            if byte == b'\r' || byte == b'\n' {
                if !line.is_empty() {
                    let text = String::from_utf8_lossy(&line).into_owned();
                    collected_stderr.push_str(&text);
                    collected_stderr.push('\n');
                    if let Some((phase, percent)) = parse_progress(text.trim())
                        && let Some(progress) = &progress
                    {
                        progress.send(CloneProgress {
                            space_path: space_path.clone(),
                            phase,
                            percent,
                        });
                    }
                    line.clear();
                }
            } else {
                line.push(byte);
            }
        }
    }
    if !line.is_empty() {
        let text = String::from_utf8_lossy(&line).into_owned();
        collected_stderr.push_str(&text);
    }
    collected_stderr
}

/// Parse a single git --progress line, e.g.
///   "Receiving objects:  45% (450/1000), 1.2 MiB"
/// → ("Receiving objects", 45)
fn parse_progress(line: &str) -> Option<(String, u32)> {
    let line = line.strip_prefix("remote: ").unwrap_or(line);
    let (phase, rest) = line.split_once(':')?;
    let phase = match phase.trim() {
        "Enumerating objects" => "Enumerating objects",
        "Counting objects" => "Counting objects",
        "Compressing objects" => "Compressing objects",
        "Receiving objects" => "Receiving objects",
        "Resolving deltas" => "Resolving deltas",
        "Updating files" => "Updating files",
        "Checking out files" => "Checking out files",
        "Filtering content" => "Filtering content",
        "Writing objects" => "Writing objects",
        _ => return None,
    };
    let percent: u32 = rest.trim_start().split_once('%')?.0.trim().parse().ok()?;
    (percent <= 100).then(|| (phase.to_owned(), percent))
}

#[cfg(test)]
mod tests {
    use super::parse_progress;
    #[test]
    fn progress_exposes_only_known_git_phases() {
        assert_eq!(
            parse_progress("Receiving objects: 45% (450/1000)"),
            Some(("Receiving objects".into(), 45))
        );
        assert_eq!(
            parse_progress("remote: Counting objects: 15%"),
            Some(("Counting objects".into(), 15))
        );
        assert!(parse_progress("synthetic-token: 45%").is_none());
        assert!(parse_progress("Receiving objects: 120%").is_none());
    }
}
