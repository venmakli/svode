use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::OnceLock;

use crate::git::{GitIdentity, GlobalIdentityResult, IdentityFieldSources, RepoIdentityResult};
use regex::Regex;

use crate::error::AppError;
use svode_core::git::cli::GitCli;

#[derive(Default)]
pub struct IdentityState {
    mutation_lock: tokio::sync::Mutex<()>,
}

impl IdentityState {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.mutation_lock.lock().await
    }
}

fn email_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[^@\s]+@[^@\s]+\.[^@\s]+$").expect("valid email regex"))
}

pub fn validate_name(name: &str) -> Result<String, AppError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(AppError::IdentityInvalid("name"));
    }
    Ok(trimmed.to_string())
}

pub fn validate_email(email: &str) -> Result<String, AppError> {
    let trimmed = email.trim();
    if !email_regex().is_match(trimmed) {
        return Err(AppError::IdentityInvalid("email"));
    }
    Ok(trimmed.to_string())
}

async fn get_global_identity_fields(
    cli: &GitCli,
) -> Result<(Option<String>, Option<String>), AppError> {
    let name_out = cli
        .exec_no_dir(&["config", "--global", "--get", "user.name"])
        .await?;
    let email_out = cli
        .exec_no_dir(&["config", "--global", "--get", "user.email"])
        .await?;
    let name = (name_out.exit_code == 0)
        .then(|| name_out.stdout.trim().to_string())
        .filter(|value| !value.is_empty());
    let email = (email_out.exit_code == 0)
        .then(|| email_out.stdout.trim().to_string())
        .filter(|value| !value.is_empty());
    Ok((name, email))
}

fn global_identity_fingerprint(name: Option<&str>, email: Option<&str>) -> String {
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    email.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn global_identity_result(name: Option<String>, email: Option<String>) -> GlobalIdentityResult {
    let fingerprint = global_identity_fingerprint(name.as_deref(), email.as_deref());
    let global = match (name, email) {
        (Some(name), Some(email)) => Some(GitIdentity { name, email }),
        _ => None,
    };
    let source = if global.is_some() {
        "global"
    } else {
        "missing"
    };
    GlobalIdentityResult {
        global,
        source,
        fingerprint,
    }
}

pub async fn get_global_identity_result(cli: &GitCli) -> Result<GlobalIdentityResult, AppError> {
    let (name, email) = get_global_identity_fields(cli).await?;
    Ok(global_identity_result(name, email))
}

pub async fn set_global_identity(cli: &GitCli, name: &str, email: &str) -> Result<(), AppError> {
    let name = validate_name(name)?;
    let email = validate_email(email)?;
    let (previous_name, previous_email) = get_global_identity_fields(cli).await?;

    write_global_identity_field(cli, "user.name", Some(&name)).await?;
    if let Err(error) = write_global_identity_field(cli, "user.email", Some(&email)).await {
        if let Err(rollback_error) =
            restore_global_identity_fields(cli, previous_name.as_deref(), previous_email.as_deref())
                .await
        {
            return Err(AppError::General(format!(
                "global identity update failed: {error}; rollback failed: {rollback_error}"
            )));
        }
        return Err(error);
    }
    Ok(())
}

async fn restore_global_identity_fields(
    cli: &GitCli,
    name: Option<&str>,
    email: Option<&str>,
) -> Result<(), AppError> {
    write_global_identity_field(cli, "user.name", name).await?;
    write_global_identity_field(cli, "user.email", email).await
}

async fn write_global_identity_field(
    cli: &GitCli,
    key: &str,
    value: Option<&str>,
) -> Result<(), AppError> {
    let output = match value {
        Some(value) => cli.exec_no_dir(&["config", "--global", key, value]).await?,
        None => {
            cli.exec_no_dir(&["config", "--global", "--unset", key])
                .await?
        }
    };
    if output.exit_code == 0 || (value.is_none() && output.exit_code == 5) {
        return Ok(());
    }
    Err(AppError::GitCommandFailed(format!(
        "git config --global {key} failed: {}",
        output.stderr.trim()
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalIdentityMutationPlan {
    Conflict,
    Unchanged,
    Update,
}

pub fn plan_global_identity_mutation(
    current: &GlobalIdentityResult,
    expected_fingerprint: &str,
    target: &GitIdentity,
) -> GlobalIdentityMutationPlan {
    if current.fingerprint != expected_fingerprint {
        return GlobalIdentityMutationPlan::Conflict;
    }
    if current.global.as_ref() == Some(target) {
        return GlobalIdentityMutationPlan::Unchanged;
    }
    GlobalIdentityMutationPlan::Update
}

pub async fn get_local_identity_fields(
    cli: &GitCli,
    repo_path: &Path,
) -> Result<(Option<String>, Option<String>), AppError> {
    let name_out = cli
        .exec(repo_path, &["config", "--local", "--get", "user.name"])
        .await?;
    let email_out = cli
        .exec(repo_path, &["config", "--local", "--get", "user.email"])
        .await?;
    let name = if name_out.exit_code == 0 {
        let value = name_out.stdout.trim().to_string();
        (!value.is_empty()).then_some(value)
    } else {
        None
    };
    let email = if email_out.exit_code == 0 {
        let value = email_out.stdout.trim().to_string();
        (!value.is_empty()).then_some(value)
    } else {
        None
    };
    Ok((name, email))
}

pub async fn set_local_identity(
    cli: &GitCli,
    repo_path: &Path,
    name: Option<&str>,
    email: Option<&str>,
) -> Result<(), AppError> {
    match (name, email) {
        (None, None) => {
            // Unset both. Git returns exit code 5 when the variable is not
            // set; treat any failure here as best-effort and ignore — the
            // post-condition is "not set", which is already satisfied.
            let _ = cli
                .exec(repo_path, &["config", "--local", "--unset", "user.name"])
                .await;
            let _ = cli
                .exec(repo_path, &["config", "--local", "--unset", "user.email"])
                .await;
            Ok(())
        }
        (Some(n), Some(e)) => {
            let n = validate_name(n)?;
            let e = validate_email(e)?;
            let out = cli
                .exec(repo_path, &["config", "--local", "user.name", &n])
                .await?;
            if out.exit_code != 0 {
                return Err(AppError::GitCommandFailed(format!(
                    "git config --local user.name failed: {}",
                    out.stderr.trim()
                )));
            }
            let out = cli
                .exec(repo_path, &["config", "--local", "user.email", &e])
                .await?;
            if out.exit_code != 0 {
                return Err(AppError::GitCommandFailed(format!(
                    "git config --local user.email failed: {}",
                    out.stderr.trim()
                )));
            }
            Ok(())
        }
        _ => Err(AppError::IdentityInvalid("both_required")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalIdentityFields {
    name: Option<String>,
    email: Option<String>,
}

pub async fn replace_local_identity_pair(
    cli: &GitCli,
    repo_path: &Path,
    name: &str,
    email: &str,
) -> Result<LocalIdentityFields, AppError> {
    let name = validate_name(name)?;
    let email = validate_email(email)?;
    let (previous_name, previous_email) = get_local_identity_fields(cli, repo_path).await?;
    let previous = LocalIdentityFields {
        name: previous_name,
        email: previous_email,
    };

    write_local_identity_field(cli, repo_path, "user.name", Some(&name)).await?;
    if let Err(error) = write_local_identity_field(cli, repo_path, "user.email", Some(&email)).await
    {
        if let Err(rollback_error) = restore_local_identity_fields(cli, repo_path, &previous).await
        {
            return Err(AppError::General(format!(
                "local identity update failed: {error}; rollback failed: {rollback_error}"
            )));
        }
        return Err(error);
    }
    Ok(previous)
}

pub async fn restore_local_identity_fields(
    cli: &GitCli,
    repo_path: &Path,
    fields: &LocalIdentityFields,
) -> Result<(), AppError> {
    write_local_identity_field(cli, repo_path, "user.name", fields.name.as_deref()).await?;
    write_local_identity_field(cli, repo_path, "user.email", fields.email.as_deref()).await
}

async fn write_local_identity_field(
    cli: &GitCli,
    repo_path: &Path,
    key: &str,
    value: Option<&str>,
) -> Result<(), AppError> {
    let output = match value {
        Some(value) => {
            cli.exec(repo_path, &["config", "--local", key, value])
                .await?
        }
        None => {
            cli.exec(repo_path, &["config", "--local", "--unset", key])
                .await?
        }
    };
    if output.exit_code == 0 || (value.is_none() && output.exit_code == 5) {
        return Ok(());
    }
    Err(AppError::GitCommandFailed(format!(
        "git config --local {key} failed: {}",
        output.stderr.trim()
    )))
}

pub async fn get_effective_identity(
    cli: &GitCli,
    repo_path: &Path,
) -> Result<RepoIdentityResult, AppError> {
    let name_out = cli
        .exec(repo_path, &["config", "--get", "user.name"])
        .await?;
    let email_out = cli
        .exec(repo_path, &["config", "--get", "user.email"])
        .await?;

    let (local_name, local_email) = get_local_identity_fields(cli, repo_path).await?;
    let local = match (&local_name, &local_email) {
        (Some(name), Some(email)) => Some(GitIdentity {
            name: name.clone(),
            email: email.clone(),
        }),
        _ => None,
    };

    if name_out.exit_code != 0 || email_out.exit_code != 0 {
        let field_sources = IdentityFieldSources {
            name: if local_name.is_some() {
                "local"
            } else {
                "missing"
            },
            email: if local_email.is_some() {
                "local"
            } else {
                "missing"
            },
        };
        let source = if local_name.is_some() || local_email.is_some() {
            "partial"
        } else {
            "missing"
        };
        return Ok(RepoIdentityResult {
            local,
            local_name,
            local_email,
            effective: None,
            field_sources,
            source,
        });
    }
    let name = name_out.stdout.trim().to_string();
    let email = email_out.stdout.trim().to_string();
    if name.is_empty() || email.is_empty() {
        let field_sources = IdentityFieldSources {
            name: if local_name.is_some() {
                "local"
            } else {
                "missing"
            },
            email: if local_email.is_some() {
                "local"
            } else {
                "missing"
            },
        };
        let source = if local_name.is_some() || local_email.is_some() {
            "partial"
        } else {
            "missing"
        };
        return Ok(RepoIdentityResult {
            local,
            local_name,
            local_email,
            effective: None,
            field_sources,
            source,
        });
    }

    let field_sources = IdentityFieldSources {
        name: if local_name.is_some() {
            "local"
        } else {
            "global"
        },
        email: if local_email.is_some() {
            "local"
        } else {
            "global"
        },
    };
    let source = match (&local_name, &local_email) {
        (Some(_), Some(_)) => "local",
        (Some(_), None) | (None, Some(_)) => "partial",
        (None, None) => "global",
    };
    Ok(RepoIdentityResult {
        local,
        local_name,
        local_email,
        effective: Some(GitIdentity { name, email }),
        field_sources,
        source,
    })
}

/// Apply identity to root + N target_spaces. Stops at the first failure and
/// returns an error annotated with the failing path.
pub async fn apply_identity_to_project(
    cli: &GitCli,
    root_path: &Path,
    name: Option<&str>,
    email: Option<&str>,
    target_spaces: &[String],
) -> Result<(), AppError> {
    set_local_identity(cli, root_path, name, email)
        .await
        .map_err(|e| {
            AppError::General(format!(
                "identity write failed for root {}: {e}",
                root_path.display()
            ))
        })?;
    for sp in target_spaces {
        let p = Path::new(sp);
        set_local_identity(cli, p, name, email)
            .await
            .map_err(|e| AppError::General(format!("identity write failed for {sp}: {e}")))?;
    }
    Ok(())
}

use super::operations_host::GitOperationHost;
use super::{FanoutPreviewEntry, GitIdentityOperations, GitSignal, GlobalIdentityMutationResult};
use std::path::PathBuf;
use svode_core::git::ops;
use svode_core::storage::config::SpaceGitType;
impl<T: GitOperationHost + Sync> GitIdentityOperations for T {
    async fn get_git_identity(&self) -> Result<GlobalIdentityResult, AppError> {
        self.require_local_git_config()?;
        let state = self.git_service().runtime();
        let cli = state.require_cli()?;
        get_global_identity_result(&cli).await
    }

    async fn set_git_identity(
        &self,
        name: String,
        email: String,
        expected_fingerprint: String,
    ) -> Result<GlobalIdentityMutationResult, AppError> {
        self.require_local_git_config()?;
        let identity_state = self.git_service().identity_state();
        let cli = self.git_service().runtime().require_cli()?;
        let _guard = identity_state.lock().await;
        let current = get_global_identity_result(&cli).await?;
        let target = GitIdentity {
            name: validate_name(&name)?,
            email: validate_email(&email)?,
        };

        match plan_global_identity_mutation(&current, &expected_fingerprint, &target) {
            GlobalIdentityMutationPlan::Conflict => Ok(GlobalIdentityMutationResult {
                status: "conflict",
                canonical: current,
            }),
            GlobalIdentityMutationPlan::Unchanged => Ok(GlobalIdentityMutationResult {
                status: "unchanged",
                canonical: current,
            }),
            GlobalIdentityMutationPlan::Update => {
                set_global_identity(&cli, &target.name, &target.email).await?;
                let canonical = get_global_identity_result(&cli).await?;
                if canonical.global.as_ref() != Some(&target) {
                    return Err(AppError::General(
                        "global Git identity did not match the requested value after save"
                            .to_string(),
                    ));
                }
                self.git_service()
                    .signal(GitSignal::GlobalIdentityChanged(()));
                Ok(GlobalIdentityMutationResult {
                    status: "updated",
                    canonical,
                })
            }
        }
    }

    async fn get_repo_identity(&self, repo_path: String) -> Result<RepoIdentityResult, AppError> {
        self.require_local_git_config()?;
        let state = self.git_service().runtime();
        let cli = state.require_cli()?;
        let path = PathBuf::from(&repo_path);
        get_effective_identity(&cli, &path).await
    }

    async fn set_repo_identity(
        &self,
        repo_path: String,
        name: Option<String>,
        email: Option<String>,
    ) -> Result<(), AppError> {
        self.require_local_git_config()?;
        let state = self.git_service().runtime();
        let cli = state.require_cli()?;
        let path = PathBuf::from(&repo_path);
        set_local_identity(&cli, &path, name.as_deref(), email.as_deref()).await
    }

    async fn get_project_fanout_preview(
        &self,
        root_path: String,
    ) -> Result<Vec<FanoutPreviewEntry>, AppError> {
        self.require_local_git_config()?;
        let state = self.git_service().runtime();
        let cli = state.require_cli()?;
        let root = PathBuf::from(&root_path);
        let cfg = svode_core::space_config::read(&root)?;

        let mut out: Vec<FanoutPreviewEntry> = Vec::new();
        if let Some(spaces) = cfg.spaces.as_ref() {
            for sp in spaces {
                let space_dir = root.join(&sp.path);
                // Skip non-existent (ghost / missing) spaces — nothing to write to.
                if !space_dir.exists() {
                    continue;
                }
                // Only non-inline spaces have their own repo to receive identity.
                let git_type = match ops::detect_space_git_type(&cli, &root, &space_dir).await {
                    Ok(gt) => gt,
                    Err(_) => continue,
                };
                if matches!(git_type, SpaceGitType::Inline) {
                    continue;
                }

                let space_name = svode_core::space_config::read(&space_dir)
                    .map(|c| c.name)
                    .unwrap_or_else(|_| {
                        space_dir
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| sp.path.clone())
                    });

                let identity = match get_effective_identity(&cli, &space_dir).await {
                    Ok(identity) => identity,
                    Err(_) => continue,
                };
                let will_replace = identity.local.is_some() || identity.source == "partial";

                out.push(FanoutPreviewEntry {
                    space_path: space_dir.to_string_lossy().to_string(),
                    space_name,
                    current_local: identity.local,
                    current_effective: identity.effective,
                    source: identity.source,
                    field_sources: identity.field_sources,
                    will_replace,
                });
            }
        }
        Ok(out)
    }

    async fn set_project_identity(
        &self,
        root_path: String,
        name: Option<String>,
        email: Option<String>,
        target_spaces: Vec<String>,
    ) -> Result<(), AppError> {
        self.require_local_git_config()?;
        let state = self.git_service().runtime();
        let cli = state.require_cli()?;
        let root: &Path = Path::new(&root_path);
        let config = svode_core::space_config::read(root)?;
        for target in &target_spaces {
            let target = Path::new(target).canonicalize()?;
            let registered =
                config.spaces.iter().flatten().any(|space| {
                    root.join(&space.path).canonicalize().ok().as_ref() == Some(&target)
                });
            if !registered
                || ops::detect_space_git_type(&cli, root, &target).await? == SpaceGitType::Inline
            {
                return Err(AppError::PathNotAccessible(
                    "Git identity target is not a registered repository".into(),
                ));
            }
        }
        apply_identity_to_project(
            &cli,
            root,
            name.as_deref(),
            email.as_deref(),
            &target_spaces,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GitIdentity, GlobalIdentityMutationPlan, global_identity_result,
        plan_global_identity_mutation,
    };

    #[test]
    fn global_identity_fingerprint_covers_partial_and_complete_config() {
        let missing = global_identity_result(None, None);
        let partial = global_identity_result(Some("Alice".to_string()), None);
        let complete = global_identity_result(
            Some("Alice".to_string()),
            Some("alice@example.test".to_string()),
        );

        assert_ne!(missing.fingerprint, partial.fingerprint);
        assert_ne!(partial.fingerprint, complete.fingerprint);
        assert_eq!(partial.source, "missing");
        assert_eq!(complete.source, "global");
    }

    #[test]
    fn global_identity_plan_rejects_stale_and_skips_same_value() {
        let current = global_identity_result(
            Some("Alice".to_string()),
            Some("alice@example.test".to_string()),
        );
        let same = current.global.clone().unwrap();
        let changed = GitIdentity {
            name: "Bob".to_string(),
            email: "bob@example.test".to_string(),
        };

        assert_eq!(
            plan_global_identity_mutation(&current, "stale", &changed),
            GlobalIdentityMutationPlan::Conflict
        );
        assert_eq!(
            plan_global_identity_mutation(&current, &current.fingerprint, &same),
            GlobalIdentityMutationPlan::Unchanged
        );
        assert_eq!(
            plan_global_identity_mutation(&current, &current.fingerprint, &changed),
            GlobalIdentityMutationPlan::Update
        );
    }
}
