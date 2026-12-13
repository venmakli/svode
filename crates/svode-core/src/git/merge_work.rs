//! Accepted merge work belongs to the repository operation, not the client
//! which later resolves a conflict. Only its exact Git lineage is retained.
use std::{
    collections::HashMap,
    future::Future,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use super::{
    GitError, cli::GitCli, pending::PendingPaths, state::GitRuntime, version_context::VersionWork,
    versions::turns,
};

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct MergeKey {
    head: String,
    incoming: Vec<u8>,
    file_identity: same_file::Handle,
    modified: Option<std::time::SystemTime>,
    created: Option<std::time::SystemTime>,
}

pub(super) async fn merge_key(
    cli: &GitCli,
    repo: &Path,
) -> Result<Option<Arc<MergeKey>>, GitError> {
    let path = cli
        .exec(
            repo,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "MERGE_HEAD",
            ],
        )
        .await?;
    if path.exit_code != 0 {
        return Err(GitError::GitCommandFailed(
            "Cannot inspect merge state".into(),
        ));
    }
    let path = Path::new(path.stdout.trim_end());
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    let modified = metadata.modified().ok();
    let created = metadata.created().ok();
    let mut incoming = Vec::new();
    file.read_to_end(&mut incoming)?;
    let file_identity = same_file::Handle::from_file(file)?;
    // Keep the original open handle for the remembered merge. Replacing
    // MERGE_HEAD with identical bytes is a distinct merge incarnation.
    let head = super::ops::repository_head_oid(cli, repo).await?;
    let after = std::fs::metadata(path)?;
    if after.modified().ok() != modified
        || after.created().ok() != created
        || after.len() != metadata.len()
        || same_file::Handle::from_path(path)? != file_identity
    {
        return Err(GitError::VersionAuthorConflict);
    }
    Ok(Some(Arc::new(MergeKey {
        head,
        incoming,
        file_identity,
        modified,
        created,
    })))
}

#[derive(Default)]
pub(crate) struct MergeWorkState(Mutex<HashMap<PathBuf, (Arc<MergeKey>, VersionWork)>>);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeAction {
    Sync,
    Resolve,
    Abort,
}

tokio::task_local! {
    static MERGE_PENDING: Arc<PendingPaths>;
    static EXPECTED_MERGE: Arc<Mutex<Option<Arc<MergeKey>>>>;
    static LANDED_HEAD: Arc<Mutex<Option<String>>>;
}

/// Called only by the accepted divergent writer after Git starts a merge.
pub(crate) async fn capture_started_merge(
    cli: &GitCli,
    repo: &Path,
    before_head: &str,
    revision: &str,
    started: bool,
) -> Result<(), GitError> {
    if let Ok(expected) = EXPECTED_MERGE.try_with(Clone::clone) {
        let key = merge_key(cli, repo).await?;
        if let Some(key) = &key
            && (!started
                || key.head != before_head
                || String::from_utf8_lossy(&key.incoming).trim() != revision)
        {
            // An unrelated pre-existing or concurrently started Git
            // operation is never claimed on the strength of a merge error.
            return Err(GitError::VersionAuthorConflict);
        }
        *expected.lock().unwrap() = key;
    }
    Ok(())
}

/// The retained authority must still refer to this exact operation at the
/// continuation's actual source/commit boundary.
pub(crate) async fn verify_merge(cli: &GitCli, repo: &Path) -> Result<(), GitError> {
    if let Ok(expected) = EXPECTED_MERGE.try_with(Clone::clone) {
        let key = expected.lock().unwrap().clone();
        if merge_key(cli, repo).await? != key {
            return Err(GitError::VersionAuthorConflict);
        }
    }
    Ok(())
}

/// Record a HEAD only at the end of an accepted Git writer, not after an
/// arbitrary read/push happened to observe external work advancing it.
pub(crate) async fn capture_landed_head(cli: &GitCli, repo: &Path) -> Result<(), GitError> {
    if let Ok(landed) = LANDED_HEAD.try_with(Clone::clone) {
        let head = super::ops::repository_head_oid(cli, repo).await?;
        *landed.lock().unwrap() = Some(head);
        let _ = EXPECTED_MERGE.try_with(|expected| *expected.lock().unwrap() = None);
    }
    Ok(())
}

/// Record only known renumber/resolve source paths, even if a subsequent
/// staging, commit or push fails. A watcher cannot reconstruct this owner.
pub(crate) fn record_paths(repo: &Path, paths: Vec<PathBuf>) {
    // During MERGE_HEAD the exact merge owner and durable evidence retain
    // all of its service/file resolution writes. Adding them to the ordinary
    // pending owner would leave stale claims if external Git aborts/replaces
    // that operation. Non-merge and post-merge work still needs registration.
    let owned_merge = EXPECTED_MERGE
        .try_with(|expected| expected.lock().unwrap().is_some())
        .unwrap_or(false);
    if !owned_merge && VersionWork::current().is_some() && !paths.is_empty() {
        let _ = MERGE_PENDING.try_with(|pending| pending.record(repo, None, paths));
    }
}

impl MergeWorkState {
    /// A status read after an external abort/replacement retires the stale
    /// live permit. Durable dirty evidence still requires explicit review,
    /// and a failed observation never guesses that the merge went away.
    pub(crate) async fn prune_replaced(&self, cli: &GitCli, repo: &Path) {
        let retained = self.0.lock().unwrap().get(repo).map(|(key, _)| key.clone());
        if let Some(retained) = retained
            && let Ok(current) = merge_key(cli, repo).await
            && current.as_ref() != Some(&retained)
        {
            let mut merges = self.0.lock().unwrap();
            if merges.get(repo).is_some_and(|(key, _)| key == &retained) {
                merges.remove(repo);
            }
        }
    }

    pub(crate) async fn run<T, F: Future<Output = Result<T, GitError>>>(
        &self,
        runtime: &GitRuntime,
        cli: &GitCli,
        repo: &Path,
        action: MergeAction,
        operation: F,
    ) -> Result<T, GitError> {
        if VersionWork::current().is_none()
            && !runtime.version_authority_active()
            && self.0.lock().unwrap().is_empty()
        {
            return operation.await;
        }
        let repo = super::access::local_repository_root(repo)?;
        let before = merge_key(cli, &repo).await?;
        let before_head = super::ops::repository_head_oid(cli, &repo).await.ok();
        let retained = {
            let mut state = self.0.lock().unwrap();
            if state
                .get(&repo)
                .is_some_and(|(key, _)| Some(key) != before.as_ref())
            {
                state.remove(&repo);
            }
            state.get(&repo).map(|(_, work)| work.clone())
        };
        let current = VersionWork::current();
        let work = if action == MergeAction::Sync {
            current
        } else {
            retained.clone().or(current)
        };
        let expected = Arc::new(Mutex::new(before.clone()));
        let landed = Arc::new(Mutex::new(None));
        let resolved_admitted = std::sync::atomic::AtomicBool::new(false);
        let run = Box::pin(async {
            if action != MergeAction::Sync {
                turns::review_allowed(&repo)?;
                if turns::defer_integration(&repo) {
                    return Err(GitError::VersionAuthorConflict);
                }
                if action == MergeAction::Resolve
                    && let Some(work) = VersionWork::current()
                {
                    // The conflict review is explicit, and the actual writer
                    // still rechecks late mixed/closing periods.
                    work.admit_merge(&repo).await?;
                    turns::commit_allowed(cli, &repo, true).await?;
                    resolved_admitted.store(true, std::sync::atomic::Ordering::Release);
                }
            }
            let _write_guard = if action == MergeAction::Resolve {
                Some(
                    super::write_guard::acquire(
                        &std::collections::BTreeSet::from([repo.clone()]),
                        &[],
                    )
                    .await?,
                )
            } else {
                None
            };
            EXPECTED_MERGE
                .scope(expected.clone(), async {
                    if action != MergeAction::Sync {
                        verify_merge(cli, &repo).await?;
                    }
                    LANDED_HEAD
                        .scope(
                            landed.clone(),
                            MERGE_PENDING.scope(runtime.pending(), operation),
                        )
                        .await
                })
                .await
        });
        let result = match &work {
            Some(work) if action != MergeAction::Sync => {
                // Explicit review adopts orphan/external work only when no
                // exact retained context exists; otherwise it continues that
                // context. The writer still checks live mixed periods.
                VersionWork::reviewing(&repo, work.scope(run)).await
            }
            Some(work) => work.scope(run).await,
            None => run.await,
        };
        let after = merge_key(cli, &repo).await?;
        if let Some(key) = after {
            let matches = expected.lock().unwrap().as_ref() == Some(&key);
            if matches
                && ((action == MergeAction::Resolve
                    && resolved_admitted.load(std::sync::atomic::Ordering::Acquire))
                    || (action == MergeAction::Sync && before.is_none()))
                && let Some(work) = work
                && work.durable_work_id().is_some()
            {
                self.0.lock().unwrap().insert(repo, (key, work));
            } else if !matches {
                self.0.lock().unwrap().remove(&repo);
            }
        } else {
            self.0.lock().unwrap().remove(&repo);
            if let Some(work) = work {
                work.scope(async {
                    // A new child HEAD produced by this accepted integration
                    // carries the same Work into its deferred root pointer.
                    let landed_head = landed.lock().unwrap().clone();
                    if let Some(head) = &landed_head
                        && super::ops::repository_head_oid(cli, &repo).await?.as_str() != head
                    {
                        return Err(GitError::VersionAuthorConflict);
                    }
                    if action != MergeAction::Abort
                        && landed_head.is_some()
                        && before_head != landed_head
                        && let Some(parent) = super::branch::parent(cli, &repo)
                            .await?
                            .filter(|parent| super::version_context::project_contains(parent))
                    {
                        let path = super::path::repo_relative_from_base(
                            &parent,
                            &repo,
                            super::path::RootMode::Reject,
                        )?;
                        work.admit_repository_paths(&parent, std::slice::from_ref(&path))
                            .await?;
                        runtime.record_pending_system(&parent, &parent, &[path]);
                    }
                    let before = runtime.pending().watermark();
                    if let Ok(status) = super::ops::full_status(cli, &repo).await {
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
                    if let Some(id) = work.durable_work_id() {
                        let paths = runtime
                            .pending()
                            .peek_under(&repo)
                            .into_iter()
                            .filter(|registration| {
                                registration
                                    .work
                                    .as_ref()
                                    .is_some_and(|known| known.same_work(&work))
                                    && super::access::local_repository_root(&registration.space)
                                        .ok()
                                        .as_ref()
                                        == Some(&repo)
                            })
                            .flat_map(|registration| registration.paths)
                            .filter_map(|path| {
                                super::version_context::physical_path(&path)
                                    .ok()?
                                    .strip_prefix(&repo)
                                    .ok()
                                    .map(Path::to_path_buf)
                            })
                            .collect::<std::collections::BTreeSet<_>>();
                        turns::replace_durable_scope(&repo, id, paths);
                    }
                    turns::settle_review(cli, &repo).await
                })
                .await?;
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{
        flow,
        host::GitHost,
        staging_tests::{TestHost, cli, git, repo, write},
        sync::SyncResult,
        version_context::AuthorSource,
    };
    use crate::runtime::identity::{ParticipantProfile, ProfileSnapshot};
    use uuid::Uuid;

    struct Fixture {
        cli: GitCli,
        _remote: tempfile::TempDir,
        local: tempfile::TempDir,
        peer: tempfile::TempDir,
    }

    impl Fixture {
        async fn new() -> Self {
            let cli = cli();
            let local = repo(&cli, true).await;
            let remote = tempfile::tempdir().unwrap();
            git(&cli, remote.path(), &["init", "--bare", "-q"]).await;
            git(
                &cli,
                local.path(),
                &["remote", "add", "origin", remote.path().to_str().unwrap()],
            )
            .await;
            git(&cli, local.path(), &["push", "-u", "origin", "HEAD"]).await;
            let branch = git(&cli, local.path(), &["branch", "--show-current"])
                .await
                .trim()
                .to_owned();
            let peer = tempfile::tempdir().unwrap();
            git(
                &cli,
                peer.path(),
                &[
                    "clone",
                    "-q",
                    "-b",
                    &branch,
                    remote.path().to_str().unwrap(),
                    ".",
                ],
            )
            .await;
            git(&cli, peer.path(), &["config", "user.name", "Incoming"]).await;
            git(
                &cli,
                peer.path(),
                &["config", "user.email", "incoming@example.test"],
            )
            .await;
            git(&cli, peer.path(), &["config", "commit.gpgsign", "false"]).await;
            Self {
                cli,
                _remote: remote,
                local,
                peer,
            }
        }

        async fn incoming(&self, path: &str, text: &str) -> String {
            write(self.peer.path(), path, text);
            git(&self.cli, self.peer.path(), &["add", "--", path]).await;
            git(
                &self.cli,
                self.peer.path(),
                &["commit", "-qm", "Incoming version"],
            )
            .await;
            git(&self.cli, self.peer.path(), &["push"]).await;
            git(&self.cli, self.peer.path(), &["rev-parse", "HEAD"])
                .await
                .trim()
                .into()
        }

        async fn diverge(&self) -> String {
            write(self.local.path(), "baseline.md", "Local version\n");
            git(&self.cli, self.local.path(), &["add", "baseline.md"]).await;
            git(
                &self.cli,
                self.local.path(),
                &["commit", "-qm", "Local version"],
            )
            .await;
            self.incoming("baseline.md", "Incoming version\n").await
        }
    }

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

    async fn author(cli: &GitCli, repo: &Path, revision: &str) -> String {
        git(
            cli,
            repo,
            &["show", "-s", "--format=%an|%ae|%cn|%ce", revision],
        )
        .await
        .trim()
        .into()
    }

    #[tokio::test]
    async fn stopped_merge_preserves_author_through_new_profile_and_spawned_continuation() {
        let fixture = Fixture::new().await;
        let root = fixture.local.path();
        let incoming = fixture.diverge().await;
        let config = std::fs::read(root.join(".git/config")).unwrap();
        let runtime = Arc::new(GitRuntime::with_cli(fixture.cli.clone()));
        let host: Arc<dyn GitHost> = Arc::new(TestHost::default());
        let old = runtime.version_work(profile("Original", "original@example.test"));
        let stopped = old
            .scope(flow::sync(&runtime, &host, root, false))
            .await
            .unwrap();
        assert!(matches!(stopped.child, SyncResult::Conflict { .. }));
        assert!(root.join(".git/MERGE_HEAD").exists());
        drop(old);
        let updated = runtime.version_work(profile("Updated", "updated@example.test"));
        write(root, "baseline.md", "Reviewed merged text\n");
        let done = updated
            .scope(flow::resolve(
                &runtime,
                &host,
                root,
                vec!["baseline.md".into()],
            ))
            .await
            .unwrap();
        assert!(done.synced(), "{done:?}");
        assert_eq!(
            author(&fixture.cli, root, "HEAD").await,
            "Original|original@example.test|Svode|runtime@svode.invalid"
        );
        assert_eq!(
            author(&fixture.cli, root, &incoming).await,
            "Incoming|incoming@example.test|Incoming|incoming@example.test"
        );
        assert_eq!(std::fs::read(root.join(".git/config")).unwrap(), config);
        assert!(runtime.merges.0.lock().unwrap().is_empty());
        assert!(runtime.pending().peek_under(root).is_empty());
    }

    #[tokio::test]
    async fn orphan_merge_needs_explicit_review_and_fast_forward_keeps_incoming_author() {
        let fixture = Fixture::new().await;
        let root = fixture.local.path();
        let incoming = fixture.diverge().await;
        let host: Arc<dyn GitHost> = Arc::new(TestHost::default());
        let runtime = Arc::new(GitRuntime::with_cli(fixture.cli.clone()));
        let old = runtime.version_work(profile("Original", "original@example.test"));
        assert!(matches!(
            old.scope(flow::sync(&runtime, &host, root, false))
                .await
                .unwrap()
                .child,
            SyncResult::Conflict { .. }
        ));
        drop(old);
        drop(runtime);
        turns::forget_live_evidence(root);
        let runtime = Arc::new(GitRuntime::with_cli(fixture.cli.clone()));
        assert!(turns::author_stop(&fixture.cli, root).await.unwrap());
        let reviewer = runtime.version_work(profile("Reviewer", "reviewer@example.test"));
        // A plain sync only reads the stopped operation; it cannot fabricate
        // the original author after a process restart.
        assert!(matches!(
            reviewer
                .scope(flow::sync(&runtime, &host, root, false))
                .await
                .unwrap()
                .child,
            SyncResult::Conflict { .. }
        ));
        write(root, "baseline.md", "Explicitly reviewed\n");
        assert!(
            reviewer
                .scope(flow::resolve(
                    &runtime,
                    &host,
                    root,
                    vec!["baseline.md".into()]
                ))
                .await
                .unwrap()
                .synced()
        );
        assert_eq!(
            author(&fixture.cli, root, "HEAD").await,
            "Reviewer|reviewer@example.test|Svode|runtime@svode.invalid"
        );
        assert_eq!(
            author(&fixture.cli, root, &incoming).await,
            "Incoming|incoming@example.test|Incoming|incoming@example.test"
        );

        // Incoming fast-forward is not a new Svode version.
        let fixture = Fixture::new().await;
        let root = fixture.local.path();
        let incoming = fixture.incoming("next.md", "Incoming only").await;
        let runtime = Arc::new(GitRuntime::with_cli(fixture.cli.clone()));
        let work = runtime.version_work(profile("Reviewer", "reviewer@example.test"));
        assert!(
            work.scope(flow::sync(&runtime, &host, root, false))
                .await
                .unwrap()
                .synced()
        );
        assert_eq!(
            git(&fixture.cli, root, &["rev-parse", "HEAD"]).await.trim(),
            incoming
        );
        assert_eq!(
            author(&fixture.cli, root, "HEAD").await,
            "Incoming|incoming@example.test|Incoming|incoming@example.test"
        );
    }
    #[tokio::test]
    async fn replacement_merge_with_identical_lineage_requires_new_review_context() {
        let fixture = Fixture::new().await;
        let root = fixture.local.path();
        let incoming = fixture.diverge().await;
        let runtime = Arc::new(GitRuntime::with_cli(fixture.cli.clone()));
        let host: Arc<dyn GitHost> = Arc::new(TestHost::default());
        let old = runtime.version_work(profile("Original", "original@example.test"));
        assert!(matches!(
            old.scope(flow::sync(&runtime, &host, root, false))
                .await
                .unwrap()
                .child,
            SyncResult::Conflict { .. }
        ));
        drop(old);
        let previous = merge_key(&fixture.cli, root).await.unwrap().unwrap();
        let retained = runtime
            .merges
            .0
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .1
            .clone();
        EXPECTED_MERGE
            .scope(
                Arc::new(Mutex::new(Some(previous.clone()))),
                MERGE_PENDING.scope(
                    runtime.pending(),
                    retained.scope(async {
                        record_paths(root, vec![root.join("baseline.md")]);
                    }),
                ),
            )
            .await;
        // Partial conflict-resolution writes stay under the exact merge,
        // never a stranded ordinary pending registration on replacement.
        assert!(runtime.pending().peek_under(root).is_empty());
        drop(retained);
        git(&fixture.cli, root, &["merge", "--abort"]).await;
        let external = fixture
            .cli
            .exec(root, &["merge", "--no-edit", &incoming])
            .await
            .unwrap();
        assert_ne!(external.exit_code, 0);
        let replacement = merge_key(&fixture.cli, root).await.unwrap().unwrap();
        assert_eq!(previous.head, replacement.head);
        assert_eq!(previous.incoming, replacement.incoming);
        assert_ne!(previous, replacement);
        runtime.status(root, false).await.unwrap();
        assert!(runtime.merges.0.lock().unwrap().is_empty());
        let reviewer = runtime.version_work(profile("Reviewer", "reviewer@example.test"));
        write(
            root,
            "baseline.md",
            "Explicit review of replacement merge
",
        );
        assert!(
            reviewer
                .scope(flow::resolve(
                    &runtime,
                    &host,
                    root,
                    vec!["baseline.md".into()]
                ))
                .await
                .unwrap()
                .synced()
        );
        assert_eq!(
            author(&fixture.cli, root, "HEAD").await,
            "Reviewer|reviewer@example.test|Svode|runtime@svode.invalid"
        );
    }

    #[tokio::test]
    async fn child_fast_forward_refuses_incompatible_parent_pointer_before_head_changes() {
        let fixture = Fixture::new().await;
        let root = repo(&fixture.cli, true).await;
        let child = root.path().join("child");
        git(
            &fixture.cli,
            root.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                fixture._remote.path().to_str().unwrap(),
                "child",
            ],
        )
        .await;
        git(
            &fixture.cli,
            root.path(),
            &["commit", "-qm", "Register child"],
        )
        .await;
        let before = git(&fixture.cli, &child, &["rev-parse", "HEAD"]).await;
        // Set tracking explicitly; the bare fixture need not have HEAD's
        // symbolic branch changed on hosts with a non-default initial branch.
        let branch = git(
            &fixture.cli,
            fixture.local.path(),
            &["branch", "--show-current"],
        )
        .await;
        git(
            &fixture.cli,
            &child,
            &[
                "branch",
                "--set-upstream-to",
                &format!("origin/{}", branch.trim()),
            ],
        )
        .await;
        let _incoming = fixture.incoming("next.md", "Incoming only").await;
        let runtime = Arc::new(GitRuntime::with_cli(fixture.cli.clone()));
        let host: Arc<dyn GitHost> = Arc::new(TestHost::default());
        let owner = runtime.version_work(profile("Pointer", "pointer@example.test"));
        owner
            .admit_repository_paths(root.path(), &["child".into()])
            .await
            .unwrap();
        let caller = runtime.version_work(profile("Caller", "caller@example.test"));
        let error = caller
            .scope(flow::sync(&runtime, &host, &child, false))
            .await
            .unwrap_err();
        assert!(
            matches!(&*error, GitError::VersionAuthorConflict),
            "{error:?}"
        );
        assert_eq!(
            git(&fixture.cli, &child, &["rev-parse", "HEAD"]).await,
            before
        );
        assert!(!child.join("next.md").exists());
        assert!(runtime.pending().peek_under(root.path()).is_empty());
    }
    #[tokio::test]
    async fn pending_pointer_and_new_parent_merge_keep_distinct_accepted_sources() {
        let root_fixture = Fixture::new().await;
        let child_fixture = Fixture::new().await;
        let cli = &root_fixture.cli;
        let root = root_fixture.local.path();
        let child = root.join("child");
        // Register and publish the child before creating independent local
        // and incoming root commits.
        git(
            cli,
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                child_fixture._remote.path().to_str().unwrap(),
                "child",
            ],
        )
        .await;
        git(cli, root, &["commit", "-qm", "Register child"]).await;
        git(cli, root, &["push"]).await;
        git(cli, root_fixture.peer.path(), &["pull", "--ff-only"]).await;
        root_fixture
            .incoming("root-incoming.md", "Incoming root")
            .await;
        git(cli, &child, &["config", "user.name", "Child host"]).await;
        git(cli, &child, &["config", "user.email", "child@example.test"]).await;
        write(&child, "next.md", "Local child");
        git(cli, &child, &["add", "next.md"]).await;
        git(cli, &child, &["commit", "-qm", "Child version"]).await;
        // A was accepted with the child version; the pointer is deferred.
        let runtime = Arc::new(GitRuntime::with_cli(cli.clone()));
        let host: Arc<dyn GitHost> = Arc::new(TestHost::default());
        let old = runtime.version_work(profile("Pointer", "pointer@example.test"));
        old.scope(async {
            old.admit_repository_paths(root, &["child".into()])
                .await
                .unwrap();
            runtime.record_pending_system(root, root, &["child".into()]);
        })
        .await;
        drop(old);
        super::super::policy::write_user_policy(
            root,
            &super::super::policy::GitUserPolicy {
                auto_sync: true,
                ..Default::default()
            },
        )
        .unwrap();
        let caller = runtime.version_work(profile("Caller", "caller@example.test"));
        let report = caller
            .scope(flow::sync(&runtime, &host, &child, false))
            .await
            .unwrap();
        assert!(report.synced(), "{report:?}");
        let parent = report.parent.unwrap();
        assert!(
            matches!(parent.result, Some(SyncResult::Success { .. })),
            "{parent:?}"
        );
        assert_eq!(
            author(cli, root, "HEAD").await,
            "Caller|caller@example.test|Svode|runtime@svode.invalid"
        );
        assert_eq!(
            author(cli, root, "HEAD^1").await,
            "Pointer|pointer@example.test|Svode|runtime@svode.invalid"
        );
        assert!(runtime.pending().peek_under(root).is_empty());
    }
    #[tokio::test]
    async fn refused_merge_does_not_claim_an_existing_external_incarnation() {
        let fixture = Fixture::new().await;
        let root = fixture.local.path();
        let incoming = fixture.diverge().await;
        git(&fixture.cli, root, &["fetch", "origin"]).await;
        let head = super::super::ops::repository_head_oid(&fixture.cli, root)
            .await
            .unwrap();
        let expected = Arc::new(Mutex::new(None));
        EXPECTED_MERGE
            .scope(expected.clone(), async {
                assert!(verify_merge(&fixture.cli, root).await.is_ok());
                let external = fixture
                    .cli
                    .exec(root, &["merge", "--no-edit", &incoming])
                    .await
                    .unwrap();
                assert_ne!(external.exit_code, 0);
                assert!(matches!(
                    verify_merge(&fixture.cli, root).await,
                    Err(GitError::VersionAuthorConflict)
                ));
                assert!(matches!(
                    capture_started_merge(&fixture.cli, root, &head, &incoming, false).await,
                    Err(GitError::VersionAuthorConflict)
                ));
                assert!(expected.lock().unwrap().is_none());
            })
            .await;
    }
    #[tokio::test]
    async fn independently_served_child_does_not_publish_an_unserved_physical_parent() {
        let parent = Fixture::new().await;
        let child_remote = Fixture::new().await;
        let cli = &parent.cli;
        let root = parent.local.path();
        let child = root.join("child");
        git(
            cli,
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                child_remote._remote.path().to_str().unwrap(),
                "child",
            ],
        )
        .await;
        git(cli, root, &["commit", "-qm", "Register child"]).await;
        git(cli, root, &["push"]).await;
        let parent_before = git(cli, root, &["rev-parse", "HEAD"]).await;
        let incoming = child_remote.incoming("New.md", "Incoming child").await;
        let runtime = Arc::new(GitRuntime::with_cli(cli.clone()));
        let host: Arc<dyn GitHost> = Arc::new(TestHost::default());
        let selected = runtime.version_work(profile("Child", "child@example.test"));
        let report = super::super::version_context::scope_project(
            child.clone(),
            selected.scope(flow::sync(&runtime, &host, &child, false)),
        )
        .await
        .unwrap();
        assert!(report.synced() && report.parent.is_none(), "{report:?}");
        assert_eq!(
            git(cli, &child, &["rev-parse", "HEAD"]).await.trim(),
            incoming
        );
        assert_eq!(git(cli, root, &["rev-parse", "HEAD"]).await, parent_before);
        assert!(runtime.pending().peek_under(root).is_empty());

        // The same physical checkout registered under the selected root
        // has ordinary child pointer publication, without guessing a
        // previous out-of-scope root author.
        let rooted = runtime.version_work(profile("Root", "root@example.test"));
        let report = super::super::version_context::scope_project(
            root.to_path_buf(),
            rooted.scope(flow::sync(&runtime, &host, &child, false)),
        )
        .await
        .unwrap();
        assert!(report.synced(), "{report:?}");
        let pointer = report.parent.expect("registered root/child publication");
        assert!(
            matches!(pointer.pointer, super::super::flow::PointerState::Published),
            "{pointer:?}"
        );
        assert_eq!(
            author(cli, root, "HEAD").await,
            "Root|root@example.test|Svode|runtime@svode.invalid"
        );
    }
}
