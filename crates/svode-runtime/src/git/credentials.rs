//! One credential plan owner per executing Git service. Tickets are
//! non-secret, short-lived and bound to the authenticated consumer and
//! exact failed operation; no credentials survive the save call.
use crate::error::AppError;
use serde::Serialize;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use svode_core::git::{
    self,
    auth::{
        self,
        credentials::{self, CredentialPlan, CredentialStorage},
    },
    cli::GitCli,
};

const TTL: Duration = Duration::from_secs(600);

#[derive(Clone, PartialEq, Eq)]
pub enum Target {
    Repository {
        space: PathBuf,
        repo: PathBuf,
        requested: String,
        remote: String,
    },
    RootClone {
        path: PathBuf,
        remote: String,
    },
    ChildClone {
        project: PathBuf,
        path: PathBuf,
        submodule: bool,
        remote: String,
    },
}
impl Target {
    fn remote(&self) -> &str {
        match self {
            Self::Repository { remote, .. }
            | Self::RootClone { remote, .. }
            | Self::ChildClone { remote, .. } => remote,
        }
    }
    pub(crate) fn repo(&self) -> Option<&Path> {
        match self {
            Self::Repository { repo, .. } => Some(repo),
            _ => None,
        }
    }
    fn is_clone(&self) -> bool {
        !matches!(self, Self::Repository { .. })
    }
    async fn effective_remote(&self, cli: &GitCli) -> Result<String, AppError> {
        if !self.is_clone() {
            return Ok(self.remote().to_owned());
        }
        // Git itself resolves URL rewrites without contacting the remote.
        // The child remote transport of `git submodule add` runs on a new
        // repository, not the superproject's local credential/url config.
        // All initial clones inspect the account context. Validate the
        // superproject separately, without adopting its helper or rewrite.
        let neutral = tempfile::tempdir().map_err(|_| unavailable())?;
        let cwd = neutral.path();
        // A conditional include can become active only after Git creates
        // the destination repository (.git path, branch, or remote URL).
        // A neutral pre-open inspection cannot prove that helper chain;
        // refuse rather than silently select/create a different store.
        let conditional = cli
            .exec_redacted(
                cwd,
                &[
                    "config",
                    "--null",
                    "--includes",
                    "--get-regexp",
                    r"^includeif\..*\.path$",
                ],
            )
            .await
            .map_err(|_| unavailable())?;
        if conditional.exit_code != 1 || !conditional.stdout.is_empty() {
            return Err(unavailable());
        }
        if let Self::ChildClone {
            project: repo,
            submodule: true,
            ..
        } = self
        {
            let root = cli
                .exec_redacted(repo, &["rev-parse", "--show-toplevel"])
                .await
                .map_err(|_| denied())?;
            if root.exit_code != 0
                || Path::new(root.stdout.trim()).canonicalize().ok().as_deref()
                    != Some(repo.as_path())
                || !git::version_context::project_contains(repo)
            {
                return Err(denied());
            }
        }
        let value = cli
            .exec_redacted(cwd, &["ls-remote", "--get-url", "--", self.remote()])
            .await
            .map_err(|_| denied())?;
        let actual = value.stdout.trim();
        if value.exit_code != 0
            || actual.lines().count() != 1
            || credentials::contains_url_credentials(actual)
            || !crate::project_provisioning::valid_clone_url(actual)
        {
            return Err(denied());
        }
        Ok(actual.to_owned())
    }
    async fn current(&self, cli: &GitCli) -> Result<(), AppError> {
        let current = match self {
            Self::Repository {
                space, requested, ..
            } => repository_target(cli, space.to_str().ok_or_else(denied)?, requested).await?,
            Self::RootClone { path, remote } => {
                root_clone_target(path.to_str().ok_or_else(denied)?, remote)?
            }
            Self::ChildClone {
                project,
                path,
                submodule,
                remote,
            } => child_clone_target(
                project.to_str().ok_or_else(denied)?,
                path.to_str().ok_or_else(denied)?,
                if *submodule {
                    "submodule"
                } else {
                    "independent"
                },
                remote,
            )?,
        };
        if current != *self {
            return Err(denied());
        }
        Ok(())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub machine_name: String,
    pub auth_method: auth::GitRemoteAuthMethod,
    pub remote_url: String,
    pub plan_id: Option<String>,
    pub storage: Option<CredentialStorage>,
}
struct Issued {
    consumer: String,
    identity: String,
    target: Target,
    plan: CredentialPlan,
    effective_remote: String,
    expires: Instant,
}
struct RefusedClone {
    consumer: String,
    target: Target,
    expires: Instant,
}
#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SaveOutcome {
    Saved,
    Failed,
    Unknown,
}
struct Receipt {
    identity: String,
    target: Target,
    outcome: SaveOutcome,
    expires: Instant,
}
#[derive(Default)]
struct State {
    issued: HashMap<String, Issued>,
    clones: Vec<RefusedClone>,
    receipts: HashMap<String, Receipt>,
}
#[derive(Default)]
pub struct CredentialOwner {
    state: Mutex<State>,
    changes: tokio::sync::Mutex<()>,
}

fn denied() -> AppError {
    AppError::General("Git remote sign-in no longer addresses the original operation".into())
}
fn unavailable() -> AppError {
    AppError::General("Git credential storage is unavailable or could not be verified".into())
}

impl CredentialOwner {
    // The actual clone owner calls this on a known auth refusal only. The
    // failed operation's URL has already been checked as credential-free.
    pub fn clone_refused(&self, consumer: &str, target: Target) {
        if !target.is_clone() || credentials::contains_url_credentials(target.remote()) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        state
            .clones
            .retain(|i| i.expires > now && !(i.consumer == consumer && i.target == target));
        if state
            .clones
            .iter()
            .filter(|i| i.consumer == consumer)
            .count()
            < 8
        {
            state.clones.push(RefusedClone {
                consumer: consumer.into(),
                target,
                expires: now + TTL,
            });
        }
    }
    pub fn clear_clone(&self, consumer: &str, target: &Target) {
        let mut state = self.state.lock().unwrap();
        state
            .clones
            .retain(|i| !(i.consumer == consumer && i.target == *target));
        state
            .issued
            .retain(|_, i| !(i.consumer == consumer && i.target == *target));
    }
    pub fn release(&self, consumer: &str) {
        let mut state = self.state.lock().unwrap();
        state.issued.retain(|_, i| i.consumer != consumer);
        state.clones.retain(|i| i.consumer != consumer);
    }
    fn authorize(&self, consumer: &str, target: &Target) -> Result<(), AppError> {
        if target.is_clone()
            && !self.state.lock().unwrap().clones.iter().any(|i| {
                i.consumer == consumer && i.target == *target && i.expires > Instant::now()
            })
        {
            return Err(denied());
        }
        if let Target::RootClone { path, .. } = target {
            if !matches!(path.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound) {
                return Err(denied());
            }
        }
        Ok(())
    }
    pub async fn plan(
        &self,
        cli: &GitCli,
        consumer: &str,
        identity: &str,
        machine_name: String,
        target: Target,
    ) -> Result<Plan, AppError> {
        self.authorize(consumer, &target)?;
        let _guard = self.changes.lock().await;
        target.current(cli).await?;
        let effective_remote = target.effective_remote(cli).await?;
        let method = auth::remote_auth_method(&effective_remote);
        if method == auth::GitRemoteAuthMethod::Ssh {
            return Ok(Plan {
                machine_name,
                auth_method: method,
                remote_url: effective_remote,
                plan_id: None,
                storage: None,
            });
        }
        if method != auth::GitRemoteAuthMethod::Https {
            return Err(unavailable());
        }
        let home = dirs::home_dir().ok_or_else(unavailable)?;
        let plan = credentials::plan(cli, target.repo(), &effective_remote, &home).await?;
        self.authorize(consumer, &target)?;
        let storage = plan.storage().clone();
        let remote_url = effective_remote.clone();
        let id = uuid::Uuid::new_v4().to_string();
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        // New inspection of this same target replaces all earlier tickets.
        state.issued.retain(|_, entry| {
            entry.expires > now && !(entry.consumer == consumer && entry.target == target)
        });
        if state
            .issued
            .values()
            .filter(|i| i.consumer == consumer)
            .count()
            >= 8
        {
            return Err(unavailable());
        }
        state.issued.insert(
            id.clone(),
            Issued {
                consumer: consumer.into(),
                identity: identity.into(),
                target,
                plan,
                effective_remote,
                expires: now + TTL,
            },
        );
        Ok(Plan {
            machine_name,
            auth_method: method,
            remote_url,
            plan_id: Some(id),
            storage: Some(storage),
        })
    }
    pub async fn save(
        &self,
        cli: &GitCli,
        consumer: &str,
        identity: &str,
        target: Target,
        id: &str,
        username: &str,
        password: &str,
    ) -> Result<(), AppError> {
        self.authorize(consumer, &target)?;
        let _guard = self.changes.lock().await;
        let issued = {
            let mut state = self.state.lock().unwrap();
            if !state.issued.get(id).is_some_and(|i| {
                i.consumer == consumer
                    && i.identity == identity
                    && i.target == target
                    && i.expires > Instant::now()
            }) {
                return Err(denied());
            }
            state.issued.remove(id).ok_or_else(denied)?
        };
        self.authorize(consumer, &target)?;
        target.current(cli).await?;
        let effective_remote = target.effective_remote(cli).await?;
        if effective_remote != issued.effective_remote {
            return Err(denied());
        }
        let home = dirs::home_dir().ok_or_else(unavailable)?;
        let result = credentials::save(
            cli,
            target.repo(),
            &effective_remote,
            &home,
            &issued.plan,
            username,
            password,
        )
        .await;
        // Retain only non-secret outcome, so an authenticated reconnect can
        // check a lost save reply without resending the secret.
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        state.receipts.retain(|_, r| r.expires > now);
        if state.receipts.len() < 256 {
            state.receipts.insert(
                id.into(),
                Receipt {
                    identity: identity.into(),
                    target,
                    outcome: if result.is_ok() {
                        SaveOutcome::Saved
                    } else {
                        SaveOutcome::Failed
                    },
                    expires: now + TTL,
                },
            );
        }
        result.map_err(AppError::from)
    }
    pub async fn check(
        &self,
        cli: &GitCli,
        identity: &str,
        target: Target,
        id: &str,
    ) -> Result<SaveOutcome, AppError> {
        target.current(cli).await?;
        let state = self.state.lock().unwrap();
        Ok(state
            .receipts
            .get(id)
            .filter(|r| r.identity == identity && r.target == target && r.expires > Instant::now())
            .map_or(SaveOutcome::Unknown, |r| r.outcome))
    }
}

pub async fn repository_target(
    cli: &GitCli,
    space: &str,
    remote: &str,
) -> Result<Target, AppError> {
    let space = Path::new(space).canonicalize().map_err(|_| denied())?;
    let output = cli
        .exec_redacted(&space, &["rev-parse", "--show-toplevel"])
        .await
        .map_err(|_| denied())?;
    if output.exit_code != 0 {
        return Err(denied());
    }
    let repo = Path::new(output.stdout.trim())
        .canonicalize()
        .map_err(|_| denied())?;
    if !git::version_context::project_contains(&repo) {
        return Err(denied());
    }
    let output = cli
        .exec_redacted(&repo, &["config", "--get", "remote.origin.url"])
        .await
        .map_err(|_| denied())?;
    if output.exit_code != 0 {
        return Err(denied());
    }
    let configured = output.stdout.trim().to_owned();
    let fetch = cli
        .exec_redacted(&repo, &["remote", "get-url", "--all", "origin"])
        .await
        .map_err(|_| denied())?;
    let push = cli
        .exec_redacted(&repo, &["remote", "get-url", "--push", "--all", "origin"])
        .await
        .map_err(|_| denied())?;
    let actual = fetch.stdout.trim().to_owned();
    if fetch.exit_code != 0
        || push.exit_code != 0
        || actual.lines().count() != 1
        || push.stdout.trim() != actual
        || (configured != remote && actual != remote)
        || credentials::contains_url_credentials(&configured)
        || credentials::contains_url_credentials(&actual)
        || (configured.contains("://") && configured.contains(['?', '#']))
        || (actual.contains("://") && actual.contains(['?', '#']))
    {
        return Err(denied());
    }
    Ok(Target::Repository {
        space,
        repo,
        requested: remote.into(),
        remote: actual,
    })
}
pub fn root_clone_target(path: &str, remote: &str) -> Result<Target, AppError> {
    let path = Path::new(path);
    if !path.is_absolute()
        || !crate::project_provisioning::valid_clone_url(remote)
        || credentials::contains_url_credentials(remote)
    {
        return Err(denied());
    }
    let mut ancestor = path.parent().ok_or_else(denied)?;
    let mut missing = vec![path.file_name().ok_or_else(denied)?];
    while !ancestor.exists() {
        if ancestor.symlink_metadata().is_ok() {
            return Err(denied());
        }
        missing.push(ancestor.file_name().ok_or_else(denied)?);
        ancestor = ancestor.parent().ok_or_else(denied)?;
    }
    let mut physical = ancestor.canonicalize().map_err(|_| denied())?;
    for segment in missing.into_iter().rev() {
        physical.push(segment);
    }
    Ok(Target::RootClone {
        path: physical,
        remote: remote.into(),
    })
}
pub fn child_clone_target(
    project: &str,
    path: &str,
    git_type: &str,
    remote: &str,
) -> Result<Target, AppError> {
    let target = crate::spaces::project_probe_path(project, path).map_err(|_| denied())?;
    let relative = git::path::repo_relative_from_base(
        Path::new(project),
        &target,
        git::path::RootMode::Reject,
    )
    .map_err(|_| denied())?;
    let folder = git::path::normalize_space_folder(&relative).map_err(|_| denied())?;
    let project = Path::new(project).canonicalize().map_err(|_| denied())?;
    git::ops::validate_clone_url(remote).map_err(|_| denied())?;
    if !crate::project_provisioning::valid_clone_url(remote)
        || !matches!(git_type, "submodule" | "independent")
    {
        return Err(denied());
    }
    Ok(Target::ChildClone {
        path: project.join(folder),
        project,
        submodule: git_type == "submodule",
        remote: remote.into(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    const URL: &str = "https://fixture.invalid/child.git";
    #[tokio::test]
    async fn credential_scope_excludes_unserved_ancestor_and_submodule_transport_uses_account_config()
     {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let repo = temp.path().join("repo");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&repo).unwrap();
        let real = GitCli::detect().unwrap();
        let wrapper = temp.path().join("git");
        svode_testkit::write_executable(&wrapper,format!("#!/bin/sh\nexport HOME='{}' XDG_CONFIG_HOME='{}' GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL='{}/.gitconfig'\nunset GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS\nexec '{}' \"$@\"\n",home.display(),home.display(),home.display(),real.git_path().display())).unwrap();
        let cli = GitCli::for_test(wrapper);
        assert_eq!(
            cli.exec_redacted(&repo, &["init"]).await.unwrap().exit_code,
            0
        );
        assert_eq!(
            cli.exec_redacted(&repo, &["remote", "add", "origin", URL])
                .await
                .unwrap()
                .exit_code,
            0
        );
        let nested = repo.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let nested_str = nested.to_str().unwrap();
        assert!(
            git::version_context::scope_project(
                nested.clone(),
                repository_target(&cli, nested_str, URL)
            )
            .await
            .is_err()
        );
        assert!(
            git::version_context::scope_project(
                repo.clone(),
                repository_target(&cli, nested_str, URL)
            )
            .await
            .is_ok()
        );
        assert_eq!(
            cli.exec_redacted(&repo, &["config", "credential.helper", "!exit 99"])
                .await
                .unwrap()
                .exit_code,
            0
        );
        assert_eq!(
            cli.exec_redacted(
                &repo,
                &[
                    "config",
                    "url.https://decoy.invalid/.insteadOf",
                    "https://fixture.invalid/"
                ]
            )
            .await
            .unwrap()
            .exit_code,
            0
        );
        let child = Target::ChildClone {
            project: repo.canonicalize().unwrap(),
            path: repo.join("child"),
            submodule: true,
            remote: URL.into(),
        };
        // Native Git 2.55 trace2 also demonstrates the actual remote-https
        // child of submodule add has global, not superproject local, config.
        assert!(child.repo().is_none());
        assert_eq!(child.effective_remote(&cli).await.unwrap(), URL);
        assert_eq!(
            cli.exec_redacted(
                &repo,
                &[
                    "config",
                    "--global",
                    "includeIf.gitdir:future/.path",
                    "/nonexistent/conditional-config"
                ]
            )
            .await
            .unwrap()
            .exit_code,
            0
        );
        assert!(child.effective_remote(&cli).await.is_err());
    }
}
