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
// This state is held by GitRuntime, not by a window or a connection.
struct Active {
    snapshot: Snapshot,
    owners: usize,
}

#[derive(Clone, Default)]
pub(crate) struct VersionAuthority(Arc<Mutex<BTreeMap<PathBuf, Active>>>);

#[derive(Clone)]
pub struct VersionWork(Arc<Work>);

struct Work {
    authority: VersionAuthority,
    source: AuthorSource,
    cli: Option<GitCli>,
    admitted: tokio::sync::Mutex<BTreeMap<PathBuf, Snapshot>>,
}

impl Drop for Work {
    fn drop(&mut self) {
        let mut active = self.authority.0.lock().unwrap_or_else(|e| e.into_inner());
        for repository in self.admitted.get_mut().keys() {
            if let Some(entry) = active.get_mut(repository) {
                entry.owners -= 1;
                if entry.owners == 0 {
                    active.remove(repository);
                }
            }
        }
    }
}

impl VersionAuthority {
    pub(crate) fn work(&self, source: AuthorSource, cli: Option<GitCli>) -> VersionWork {
        VersionWork(Arc::new(Work {
            authority: self.clone(),
            source,
            cli,
            admitted: Default::default(),
        }))
    }
}

tokio::task_local! {
    static WORK: VersionWork;
}

impl VersionWork {
    /// The owner can retain this context across its deferred work and re-enter
    /// it explicitly in another task. Tokio task locals do not propagate to
    /// spawned tasks. The transport never sends these values.
    pub fn current() -> Option<Self> {
        WORK.try_with(Clone::clone).ok()
    }

    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        WORK.scope(self.clone(), future).await
    }

    /// The caller supplies the actual repositories of its planned mutation.
    /// Resolve their effective identities before admission and admit the
    /// complete set atomically, before changing sources. A failed admission
    /// reserves none of the new repositories.
    pub async fn admit(
        &self,
        repositories: impl IntoIterator<Item = PathBuf>,
    ) -> Result<(), GitError> {
        let Some(cli) = &self.0.cli else {
            // Data operations may still work with Git unavailable.
            return Ok(());
        };
        let mut admitted = self.0.admitted.lock().await;
        let repositories = repositories
            .into_iter()
            .map(|repository| super::access::local_repository_root(&repository))
            .collect::<Result<BTreeSet<_>, _>>()?;
        let mut pending = BTreeMap::new();
        for repository in repositories {
            if !admitted.contains_key(&repository) {
                let snapshot = self.0.source.resolve(cli, &repository).await?;
                pending.insert(repository, snapshot);
            }
        }

        let mut active = self.0.authority.0.lock().unwrap_or_else(|e| e.into_inner());
        for (repository, snapshot) in &pending {
            if active
                .get(repository)
                .is_some_and(|entry| entry.snapshot != *snapshot)
            {
                return Err(GitError::VersionAuthorConflict);
            }
        }
        for (repository, snapshot) in pending {
            let entry = active.entry(repository.clone()).or_insert_with(|| Active {
                snapshot: snapshot.clone(),
                owners: 0,
            });
            entry.owners += 1;
            admitted.insert(repository, snapshot);
        }
        Ok(())
    }
}

/// Existing unmanaged paths never enter a work scope. For immediate manual
/// and system writers this helper is also the preflight before staging.
pub async fn admit_repositories(
    repositories: impl IntoIterator<Item = PathBuf>,
) -> Result<(), GitError> {
    if let Some(work) = VersionWork::current() {
        work.admit(repositories).await?;
    }
    Ok(())
}

pub(crate) async fn commit_author(
    repository: &Path,
    paths: &[String],
) -> Result<Option<EffectiveAuthor>, GitError> {
    let Some(work) = VersionWork::current() else {
        return Ok(None);
    };
    let repository = super::access::local_repository_root(repository)?;
    work.admit([repository.clone()]).await?;
    let admitted = work.0.admitted.lock().await;
    match admitted.get(&repository) {
        Some(Snapshot::Ready(author)) => Ok(Some(author.clone())),
        Some(Snapshot::Unavailable { failure, exit_code }) => Err(staging::failure_with(
            failure.clone(),
            "command_failed",
            Some(*exit_code),
            paths,
        )),
        None => Err(GitError::GitNotFound),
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
}
