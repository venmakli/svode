use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use svode_core::git::cli::GitCli;
use svode_core::git::host::{GitHost, HostFuture};
use svode_core::git::operations::SharedError;
use svode_core::git::policy::{GitUserPolicy, write_user_policy};
use svode_core::git::transfer::{TransferDirection, TransferObserver, TransferProgress};
use svode_core::git::versions::turns;
use svode_core::index::IndexKey;
use svode_core::space_config::{self, SpaceConfig};

use super::*;
use crate::project_runtime::{ProjectHost, ProjectRuntime};
use crate::signals::ProjectSignal;

#[derive(Clone, Default)]
pub(super) struct Placement {
    projects: Arc<ProjectRuntime>,
    pub(super) signals: Arc<Mutex<Vec<GitSignal>>>,
}

impl GitEffects for Placement {
    fn message_language(&self) -> MessageLanguage {
        MessageLanguage::En
    }

    fn client_visible(&self, _: &str) -> bool {
        true
    }

    fn project_runtime(&self) -> &ProjectRuntime {
        &self.projects
    }

    fn signal(&self, signal: GitSignal) {
        self.signals.lock().unwrap().push(signal);
    }

    fn authorize_repository<'a>(&'a self, _: &'a Path) -> HostFuture<'a, Result<(), GitError>> {
        Box::pin(async { Ok(()) })
    }

    fn invalidate_repository_access<'a>(
        &'a self,
        _: &'a GitCli,
        _: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn record_write_evidence<'a>(&'a self, _: &'a GitCli, _: &'a Path) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn refresh_synced_repository<'a>(&'a self, _: &'a GitCli, _: &'a Path) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn invalidate_actor_space<'a>(&'a self, _: &'a Path) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn invalidate_committed_actors(&self, _: &Path) {}
    fn refresh_unsent_lfs(&self, _: &Path) {}
}

impl ProjectHost for GitService {
    fn git(&self) -> Option<&GitService> {
        Some(self)
    }

    async fn repair_project(&self, _: &Path) {}
    async fn repair_scope(&self, _: &Path, _: &Path) {}
    async fn release_index_keys(&self, _: Vec<IndexKey>) {}
    async fn space_unready(&self, _: IndexKey) {}
    fn publish(&self, _: ProjectSignal) {}
    fn commit_creations(&self, _: &Path) {}
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

pub(super) fn project(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "test@example.test"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    space_config::write(root, &SpaceConfig::named("Project")).unwrap();
    std::fs::write(
        root.join(".gitignore"),
        ".svode/local.json\n.svode/index.db*\n.svode/routines.db*\n",
    )
    .unwrap();
    edit(root, "Page.md", "Base");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "Base"]);
    write_user_policy(
        root,
        &GitUserPolicy {
            auto_commit_content: true,
            ..GitUserPolicy::default()
        },
    )
    .unwrap();
}

fn edit(root: &Path, name: &str, body: &str) {
    std::fs::write(root.join(name), format!("---\ntitle: Page\n---\n{body}\n")).unwrap();
}

pub(super) fn service(config: &Path) -> (GitService, Placement) {
    let effects = Placement::default();
    let service = GitService::new(
        Arc::new(GitRuntime::new()),
        effects.clone(),
        Handle::current(),
        config,
    );
    (service, effects)
}

fn commit_count(root: &Path) -> usize {
    git(root, &["rev-list", "--count", "HEAD"])
        .trim()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn leaving_a_page_makes_a_version_and_preserves_foreign_staging() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("project");
    project(&root);
    let (service, _) = service(temp.path());
    edit(&root, "Page.md", "An edit");
    std::fs::write(root.join("foreign.txt"), "Staged by another writer").unwrap();
    git(&root, &["add", "foreign.txt"]);

    #[cfg(unix)]
    let client_path = {
        let alias = temp.path().join("client-path");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        alias
    };
    #[cfg(not(unix))]
    let client_path = root.clone();
    service.files_touched(&root);
    service.leave_page(&client_path, "Page.md").unwrap();
    tokio::time::timeout(Duration::from_secs(12), async {
        while commit_count(&root) == 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        git(&root, &["show", "--pretty=format:", "--name-only", "HEAD"]).trim(),
        "Page.md"
    );
    assert_eq!(
        git(&root, &["diff", "--cached", "--name-only"]).trim(),
        "foreign.txt"
    );
    assert_eq!(
        git(&root, &["log", "-1", "--format=%an <%ae>"]).trim(),
        "Test <test@example.test>"
    );
    service.close_on_quit().await;
}

#[tokio::test]
async fn terminal_observers_share_one_turn_and_a_repeated_end_is_harmless() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("project");
    project(&root);
    let (service, _) = service(temp.path());
    let terminal = root.to_str().unwrap();

    // An exit can arrive while the observer is still opening the turn.
    service.observe_terminal(terminal, Some(root.clone()));
    service.observe_terminal(terminal, None);
    service.await_turn_jobs().await;
    assert!(!turns::holds(&root));
    assert_eq!(commit_count(&root), 1);

    service.observe_terminal(terminal, Some(root.clone()));
    service.observe_terminal(terminal, Some(root.clone()));
    service.await_turn_jobs().await;
    assert!(turns::holds(&root));
    let observed_key = format!("terminal:{terminal}");
    assert!(turns::work_for_turn(&observed_key).is_some());
    assert!(turns::work_for_turn_at(&observed_key, &root).is_none());
    edit(&root, "Page.md", "During the turn");
    service.close_versions(std::slice::from_ref(&root)).await;
    assert_eq!(commit_count(&root), 1);

    service.observe_terminal(terminal, None);
    service.observe_terminal(terminal, None);
    service.await_turn_jobs().await;
    assert!(!turns::holds(&root));
    assert_eq!(commit_count(&root), 2);
    assert_eq!(
        git(&root, &["show", "--pretty=format:", "--name-only", "HEAD"]).trim(),
        "Page.md"
    );
    service.close_on_quit().await;
}

#[tokio::test]
async fn auto_version_stays_until_the_last_live_turn_releases_the_repository() {
    use crate::git::AutoVersionOutcome;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("project");
    project(&root);
    let (service, _) = service(temp.path());
    let (turn, _) = service.routine_began(&root).await.unwrap();
    service.settle_version(root.clone(), Err(GitError::VersionAuthorConflict));
    service.retire_project_paths([root.clone()].into(), HashSet::new());
    assert!(matches!(
        service.auto_version(&root).unwrap().outcome,
        AutoVersionOutcome::Stopped { .. }
    ));

    service.end_turn_later_holding(turn, Some(Arc::new(())));
    service.await_turn_jobs().await;
    assert!(matches!(
        service.auto_version(&root).unwrap().outcome,
        AutoVersionOutcome::Unknown
    ));
}

#[tokio::test]
async fn routine_began_closes_prior_content_and_groups_until_last_outcome() {
    use svode_core::git::version_context::VersionWork;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("project");
    project(&root);
    let (service, _) = service(temp.path());
    edit(&root, "Page.md", "Before the Routine");
    assert!(VersionWork::current().is_none());

    let (first, first_work) = service.routine_began(&root).await.unwrap();
    assert!(first_work.is_some());
    assert!(turns::work_for_turn(&first).is_some());
    let id = first.strip_prefix("routine:").unwrap();
    assert_eq!(id, id.to_ascii_lowercase());
    assert!(ulid::Ulid::from_string(id).is_ok());
    assert!(VersionWork::current().is_none());
    assert!(turns::holds(&root));
    assert_eq!(commit_count(&root), 2);
    assert!(git(&root, &["show", "HEAD:Page.md"]).contains("Before the Routine"));

    edit(&root, "Page.md", "During the first Routine");
    let (second, second_work) = service.routine_began(&root).await.unwrap();
    assert_ne!(first, second);
    assert!(second_work.is_some());
    assert!(turns::work_for_turn(&second).is_some());
    let first_original = turns::work_for_turn_at(&first, &root).unwrap();
    let second_original = turns::work_for_turn_at(&second, &root).unwrap();
    assert!(first_original.same_work(first_work.as_ref().unwrap()));
    assert!(second_original.same_work(second_work.as_ref().unwrap()));
    assert!(!first_original.same_work(&second_original));
    assert!(turns::work_for_turn_at(&second, temp.path()).is_none());
    drop(first_original);
    drop(second_original);
    edit(&root, "Second.md", "During the second Routine");
    service.close_versions(std::slice::from_ref(&root)).await;
    assert_eq!(commit_count(&root), 2);

    service.end_turn_later_holding(first.clone(), None);
    service.await_turn_jobs().await;
    assert!(turns::holds(&root));
    assert!(turns::work_for_turn(&first).is_none());
    assert!(turns::work_for_turn_at(&first, &root).is_none());
    assert!(turns::work_for_turn(&second).is_some());
    assert!(turns::work_for_turn_at(&second, &root).is_some());
    assert_eq!(commit_count(&root), 2);

    service.end_turn_later_holding(second.clone(), None);
    service.await_turn_jobs().await;
    assert!(!turns::holds(&root));
    assert_eq!(commit_count(&root), 3);
    assert_eq!(
        git(&root, &["show", "--pretty=format:", "--name-only", "HEAD"]).trim(),
        "Page.md\nSecond.md"
    );
    assert_eq!(
        git(&root, &["log", "-1", "--format=%an <%ae>"]).trim(),
        "Test <test@example.test>"
    );

    service.end_turn_later_holding(first, None);
    service.end_turn_later_holding(second, None);
    service.await_turn_jobs().await;
    assert_eq!(commit_count(&root), 3);
    service.close_on_quit().await;
}

#[tokio::test]
async fn routine_began_retains_current_work_and_refuses_incompatible_fallback() {
    use svode_core::git::version_context::{
        AuthorSource, VersionWork, project_contains, scope_project,
    };
    use svode_core::runtime::identity::{ParticipantProfile, ProfileSnapshot};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("project");
    project(&root);
    let (service, _) = service(temp.path());
    let original = service
        .runtime()
        .version_work(AuthorSource::Participant(ProfileSnapshot {
            participant_id: uuid::Uuid::new_v4(),
            profile: Some(ParticipantProfile {
                name: "Routine Participant".into(),
                email: "routine@example.test".into(),
            }),
            revision: uuid::Uuid::new_v4(),
        }));
    let (key, returned) = scope_project(
        root.clone(),
        original.scope(async {
            original.admit([root.clone()]).await.unwrap();
            service.routine_began(&root).await.unwrap()
        }),
    )
    .await;
    let returned = returned.unwrap();
    let retained = turns::work_for_turn(&key).unwrap();
    assert!(VersionWork::current().is_none());
    assert!(project_contains(temp.path()), "scope must not leak");
    // Both the returned context and the Git period preserve the admitted
    // project boundary of the caller, even after its original scope ends.
    for work in [&returned, &retained] {
        work.scope(async {
            assert!(project_contains(&root));
            assert!(!project_contains(temp.path()));
        })
        .await;
    }
    drop(original);

    // An unscoped Routine cannot annex the live participant-owned period
    // as local GitConfig work. Preparation fails before joining a second turn.
    let rejected = service.routine_began(&root).await;
    assert!(matches!(rejected, Err(GitError::VersionAuthorConflict)));
    assert_eq!(commit_count(&root), 1);
    assert!(turns::holds(&root));
    returned
        .scope(async {
            edit(&root, "Page.md", "Accepted participant Routine work");
        })
        .await;
    drop(returned);
    drop(retained);
    service.end_turn_later_holding(key, None);
    service.await_turn_jobs().await;
    assert!(!turns::holds(&root));
    assert_eq!(commit_count(&root), 2);
    assert_eq!(
        git(&root, &["log", "-1", "--format=%an <%ae>"]).trim(),
        "Routine Participant <routine@example.test>"
    );
    service.close_on_quit().await;
}

#[tokio::test]
async fn close_retires_only_unserved_repositories_and_quit_flushes_pending_versions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("project");
    let inline = root.join("inline");
    let other = temp.path().canonicalize().unwrap().join("other");
    project(&root);
    project(&other);
    std::fs::create_dir(&inline).unwrap();
    space_config::write(&inline, &SpaceConfig::named("Other observer")).unwrap();
    git(&root, &["add", "inline/.svode/config.json"]);
    git(&root, &["commit", "--amend", "-q", "--no-edit"]);
    let (service, placement) = service(temp.path());
    for path in [&root, &inline, &other] {
        placement
            .projects
            .open_project(&service, path)
            .await
            .unwrap();
    }
    edit(&root, "Page.md", "First pending edit");
    edit(&other, "Page.md", "Second pending edit");
    service.files_touched(&root);
    service.files_touched(&other);
    assert!(service.has_version_timer(&root));
    assert!(service.has_version_timer(&other));

    placement
        .projects
        .close_project(&service, &root, false)
        .await;
    assert!(
        service.has_version_timer(&root),
        "an inline project still serves the repository"
    );
    placement
        .projects
        .close_project(&service, &inline, false)
        .await;
    assert!(!service.has_version_timer(&root));
    assert!(service.has_version_timer(&other));
    assert_eq!(commit_count(&root), 1);
    service.close_on_quit().await;
    for path in [&root, &other] {
        assert_eq!(commit_count(path), 2);
        assert!(!service.has_version_timer(path));
    }
    placement.projects.close_all(&service).await;
}

#[tokio::test]
async fn a_child_repository_routes_transfer_and_sync_completion_to_its_projects() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("project");
    let child = root.join("child");
    let elsewhere = temp.path().canonicalize().unwrap().join("unrelated");
    project(&root);
    project(&child);
    project(&elsewhere);
    let (service, placement) = service(temp.path());
    for path in [&root, &child, &elsewhere] {
        placement
            .projects
            .open_project(&service, path)
            .await
            .unwrap();
    }
    let expected = HashSet::from([
        root.to_string_lossy().into_owned(),
        child.to_string_lossy().into_owned(),
    ]);
    service.publish_sync_state(&child, true, false, None, None);
    let progress = Arc::new(Mutex::new(Vec::new()));
    for (connection, project) in [root.as_path(), child.as_path(), elsewhere.as_path()]
        .into_iter()
        .enumerate()
    {
        let project = project.to_string_lossy().into_owned();
        let target = project.clone();
        let progress = progress.clone();
        service
            .transfers()
            .subscribe(
                connection as u64,
                project,
                crate::stream::Stream::new(move |frame| {
                    progress.lock().unwrap().push((
                        target.clone(),
                        serde_json::from_str::<serde_json::Value>(&frame).unwrap(),
                    ));
                    true
                }),
            )
            .unwrap();
    }
    progress.lock().unwrap().clear();
    service.transfer_progress(
        &child,
        Some(&TransferProgress {
            direction: TransferDirection::Upload,
            file: 1,
            files: 1,
            path: "media/video.mov".into(),
            bytes: 1,
            size: 2,
        }),
    );
    placement
        .projects
        .close_project(&service, &root, false)
        .await;
    service.transfer_progress(&child, None);
    let frames = progress.lock().unwrap();
    for position in [1, 2] {
        let targets = frames
            .iter()
            .filter_map(|(project, frame)| (frame["position"] == position).then(|| project.clone()))
            .collect::<HashSet<_>>();
        assert_eq!(targets, expected);
    }
    assert!(
        frames
            .iter()
            .any(|(_, frame)| frame["update"]["progress"]["path"] == "media/video.mov")
    );
    drop(frames);

    let error = SharedError::from(GitError::NoRemote);
    service.publish_sync_state(&child, false, false, None, Some(&error));
    let signals = placement.signals.lock().unwrap();
    for active in [true, false] {
        let targets = signals
            .iter()
            .filter_map(|signal| match signal {
                GitSignal::SyncState {
                    project_path,
                    active: observed,
                    error,
                    ..
                } if *observed == active => {
                    assert_eq!(error.is_some(), !active);
                    Some(project_path.clone())
                }
                _ => None,
            })
            .collect::<HashSet<_>>();
        assert_eq!(targets, expected);
    }
}

#[tokio::test]
async fn structural_paths_stay_grouped_until_leaving_a_created_page() {
    use svode_core::git::pending::{StructuralChange, StructuralOp};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("project");
    project(&root);
    let (service, _) = service(temp.path());
    let commits = service.autocommit();
    let page = root.join("Untitled.md");
    let order = root.join(".svode/order.json");
    edit(&root, "Untitled.md", "Draft");
    std::fs::write(&order, r#"{".":["Untitled"]}"#).unwrap();
    commits.schedule_structural_paths(
        root.clone(),
        root.clone(),
        StructuralChange::new(StructuralOp::Create("Untitled.md".into())).creating(page.clone()),
        vec![order, page],
    );
    // The immediate operation check ran and keeps the new Page's group open.
    tokio::time::timeout(Duration::from_secs(12), async {
        while service
            .next_version_wait(&root)
            .is_none_or(|wait| wait < Duration::from_secs(10))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(commit_count(&root), 1);
    service.leave_page(&root, "Untitled.md").unwrap();
    tokio::time::timeout(Duration::from_secs(12), async {
        while commit_count(&root) == 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let included = git(&root, &["show", "--pretty=format:", "--name-only", "HEAD"]);
    assert_eq!(
        included.trim().lines().collect::<HashSet<_>>(),
        HashSet::from([".svode/order.json", "Untitled.md"])
    );
    service.close_on_quit().await;
}
