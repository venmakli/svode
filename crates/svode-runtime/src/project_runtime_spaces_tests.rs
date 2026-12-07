//! An open project follows `spaces` in its root config on disk (Stage 11 05
//! «Открытый Desktop следует `spaces` на диске», «Коммиты создания» n. 2 and
//! 6, invariant 7): what a change by another process opens, closes and
//! announces, that a change applies once, and the creation commit of a
//! picked-up Space.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use svode_core::git::GitError;
use svode_core::git::autocommit::AutocommitService;
use svode_core::git::cli::GitCli;
use svode_core::git::flow::{ParentPublication, SyncReport};
use svode_core::git::host::{GitHost, HostFuture};
use svode_core::git::operations::SharedError;
use svode_core::git::policy::{GitUserPolicy, write_user_policy};
use svode_core::git::state::GitRuntime;
use svode_core::git::versions::MessageLanguage;
use svode_core::git::versions::auto::{AutoVersions, Closing, close};
use svode_core::project::scaffold::{self, Storage};
use svode_core::project::space::{SpaceCreate, create};
use svode_core::storage::config::SpaceGitType;

use super::*;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// A project repository with a committed scaffold, no hooks of the machine
/// and the given device flags, open in a window runtime.
struct Project {
    _temp: tempfile::TempDir,
    root: PathBuf,
    runtime: Arc<GitRuntime>,
    host: Arc<QuietHost>,
    project_runtime: ProjectRuntime,
}

/// The window effects a reconciliation asked for, recorded instead of done.
#[derive(Default)]
struct Recorded {
    repaired: Mutex<Vec<PathBuf>>,
    rebuilt: Mutex<Vec<IndexKey>>,
    unready: Mutex<Vec<IndexKey>>,
    events: Mutex<Vec<(String, serde_json::Value)>>,
    commits: Mutex<Vec<PathBuf>>,
}

impl ProjectHost for Recorded {
    async fn repair_project(&self, _project: &Path) {}

    async fn release_index_keys(&self, _keys: Vec<IndexKey>) {}

    async fn repair_scope(&self, _project: &Path, dir: &Path) {
        self.repaired.lock().unwrap().push(dir.to_path_buf());
    }

    async fn space_unready(&self, key: IndexKey) {
        self.unready.lock().unwrap().push(key);
    }

    fn publish(&self, signal: ProjectSignal) {
        let envelope = serde_json::to_value(signal).unwrap();
        self.events.lock().unwrap().push((
            envelope["name"].as_str().unwrap().to_string(),
            envelope["payload"].clone(),
        ));
    }

    fn commit_creations(&self, project: &Path) {
        self.commits.lock().unwrap().push(project.to_path_buf());
    }
}

impl Recorded {
    fn rebuilt(&self) -> Vec<IndexKey> {
        self.rebuilt.lock().unwrap().clone()
    }

    /// `(event, spaceId)` of each window event, sorted.
    fn events(&self) -> Vec<(String, String)> {
        let mut events = self
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|(event, payload)| {
                (
                    event.clone(),
                    payload["spaceId"].as_str().unwrap().to_string(),
                )
            })
            .collect::<Vec<_>>();
        events.sort();
        events
    }

    fn commit_requests(&self) -> usize {
        self.commits.lock().unwrap().len()
    }
}

impl Project {
    async fn new(policy: GitUserPolicy) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project").canonicalize_or_create();
        let hooks = temp.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Fixture"]);
        git(&root, &["config", "user.email", "fixture@example.test"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        git(
            &root,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        scaffold::scaffold(&root, "Root", "", "", Storage::Own).unwrap();
        std::fs::write(root.join("note.md"), "# Note\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "Base"]);
        write_user_policy(&root, &policy).unwrap();
        Self {
            _temp: temp,
            root,
            runtime: Arc::new(GitRuntime::new()),
            host: Arc::new(QuietHost),
            project_runtime: ProjectRuntime::default(),
        }
    }

    async fn open(&self) {
        self.project_runtime
            .open_project(&Recorded::default(), &self.root)
            .await
            .unwrap();
        self.project_runtime.await_index_tasks().await;
    }

    /// A Space created the way another process creates it: the core
    /// operation, which commits nothing.
    async fn create(&self, folder: &str, git_type: SpaceGitType) -> String {
        create(
            &self.runtime,
            self.host.as_ref(),
            SpaceCreate {
                project: self.root.clone(),
                name: format!("Space {folder}"),
                folder: folder.to_string(),
                git_type,
                icon: None,
                description: None,
            },
        )
        .await
        .unwrap()
        .id
    }

    /// The pickup of the window runtime, as the watcher and a pull run it,
    /// with its window effects recorded; the pools it asked to rebuild
    /// rebuild here.
    async fn pick_up(&self) -> (SpacesChange, Recorded) {
        let effects = Recorded::default();
        let change = self
            .project_runtime
            .reconcile_spaces(&effects, &self.root, true)
            .await
            .unwrap();
        self.rebuild(&effects).await;
        (change, effects)
    }

    /// The reconciliation a Space command of the window runs after its
    /// operation.
    async fn reconcile_own(&self) -> (SpacesChange, Recorded) {
        let effects = Recorded::default();
        let change = self
            .project_runtime
            .reconcile_spaces(&effects, &self.root, false)
            .await
            .unwrap();
        self.rebuild(&effects).await;
        (change, effects)
    }

    async fn rebuild(&self, effects: &Recorded) {
        let rebuilt = self.project_runtime.await_index_tasks().await;
        *effects.rebuilt.lock().unwrap() = rebuilt;
    }

    fn service(&self) -> AutocommitService {
        AutocommitService::new(self.runtime.clone(), self.host.clone())
    }

    fn key(&self, space_id: &str) -> IndexKey {
        IndexKey::Space {
            project: self.root.clone(),
            space_id: space_id.to_string(),
        }
    }

    fn root_key(&self) -> IndexKey {
        IndexKey::Root(self.root.clone())
    }

    async fn pages(&self, key: &IndexKey) -> Vec<String> {
        let pool = self
            .project_runtime
            .index()
            .existing_pool(key)
            .await
            .unwrap();
        sqlx::query_scalar("SELECT file_path FROM pages ORDER BY file_path")
            .fetch_all(&pool)
            .await
            .unwrap()
    }

    async fn routine_keys(&self) -> Vec<IndexKey> {
        let mut keys = self
            .project_runtime
            .routines()
            .open_keys_for_project(&self.root)
            .await;
        keys.sort_by_key(|key| format!("{key:?}"));
        keys
    }

    fn subjects(&self) -> Vec<String> {
        git(&self.root, &["log", "--format=%s"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn committed(&self, rev: &str) -> Vec<String> {
        let mut files = git(&self.root, &["show", "--name-only", "--format=", rev])
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        files.sort();
        files
    }

    fn write_spaces(&self, spaces: serde_json::Value) {
        let path = self.root.join(".svode/config.json");
        let mut config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["spaces"] = spaces;
        std::fs::write(path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    }

    fn space_refs(&self) -> serde_json::Value {
        let config: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(self.root.join(".svode/config.json")).unwrap(),
        )
        .unwrap();
        config["spaces"].clone()
    }
}

trait CanonicalOrCreate {
    fn canonicalize_or_create(self) -> PathBuf;
}

impl CanonicalOrCreate for PathBuf {
    fn canonicalize_or_create(self) -> PathBuf {
        std::fs::create_dir_all(&self).unwrap();
        self.canonicalize().unwrap()
    }
}

fn structural() -> GitUserPolicy {
    GitUserPolicy {
        auto_commit_structural: true,
        ..GitUserPolicy::default()
    }
}

#[tokio::test]
async fn spaces_another_process_adds_open_their_pools_and_leave_the_root_index() {
    let project = Project::new(GitUserPolicy::default()).await;
    project.open().await;

    // E7: the inline folder and its page reach the root index before its
    // `SpaceRef` is seen.
    let inline = project.create("ext-inline", SpaceGitType::Inline).await;
    std::fs::write(project.root.join("ext-inline/probe.md"), "# Probe\n").unwrap();
    project
        .project_runtime
        .repair_space(&project.root_key())
        .await
        .unwrap();
    assert!(
        project
            .pages(&project.root_key())
            .await
            .contains(&"ext-inline/probe.md".to_string())
    );
    let independent = project.create("ext-indep", SpaceGitType::Independent).await;
    let submodule = project.create("ext-sub", SpaceGitType::Submodule).await;

    let (change, effects) = project.pick_up().await;
    let rebuild = effects.rebuilt();

    let mut added = change
        .added
        .iter()
        .map(|space| (space.id.clone(), space.folder.clone(), space.status))
        .collect::<Vec<_>>();
    added.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected = vec![
        (inline.clone(), "ext-inline".to_string(), SpaceStatus::Ready),
        (
            independent.clone(),
            "ext-indep".to_string(),
            SpaceStatus::Ready,
        ),
        (submodule.clone(), "ext-sub".to_string(), SpaceStatus::Ready),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(added, expected);
    for id in [&inline, &independent, &submodule] {
        assert!(
            project
                .project_runtime
                .index()
                .existing_pool(&project.key(id))
                .await
                .is_some()
        );
        assert!(rebuild.contains(&project.key(id)));
    }
    assert!(rebuild.contains(&project.root_key()));
    let routine_keys = project.routine_keys().await;
    for id in [&inline, &independent, &submodule] {
        assert!(routine_keys.contains(&project.key(id)), "{routine_keys:?}");
    }

    // Each ready Space gets its local Git policy.
    let mut repaired = effects.repaired.lock().unwrap().clone();
    repaired.sort();
    assert_eq!(
        repaired,
        ["ext-indep", "ext-inline", "ext-sub"].map(|folder| project.root.join(folder))
    );

    // The window hears of each Space and reads its lists again.
    let events = effects.events();
    let mut expected_events = [&inline, &independent, &submodule]
        .map(|id| ("space:added".to_string(), id.clone()))
        .to_vec();
    expected_events.sort();
    assert_eq!(events, expected_events);
    let payload = effects.events.lock().unwrap()[0].1.clone();
    assert_eq!(
        payload["projectPath"].as_str(),
        Some(project.root.to_str().unwrap())
    );

    // The inline pages belong to their Space only.
    let root_pages = project.pages(&project.root_key()).await;
    assert!(
        !root_pages.iter().any(|path| path.starts_with("ext-")),
        "{root_pages:?}"
    );
    assert!(root_pages.contains(&"note.md".to_string()));
    assert!(
        project
            .pages(&project.key(&inline))
            .await
            .contains(&"probe.md".to_string())
    );

    // The pickup asks for the creation commits of the added Spaces.
    assert_eq!(effects.commit_requests(), 1);

    // Observing the same `spaces` again changes nothing.
    let (again, effects) = project.pick_up().await;
    assert!(again.is_empty());
    assert!(effects.rebuilt().is_empty());
    assert!(effects.events().is_empty());
    assert_eq!(effects.commit_requests(), 0);
}

#[tokio::test]
async fn a_removed_space_ref_closes_its_pools_and_an_unreadable_config_keeps_them() {
    let project = Project::new(GitUserPolicy::default()).await;
    let kept = project.create("kept", SpaceGitType::Inline).await;
    let gone = project.create("gone", SpaceGitType::Inline).await;
    let lost = project.create("lost", SpaceGitType::Inline).await;
    std::fs::write(project.root.join("gone/page.md"), "# Page\n").unwrap();
    project.open().await;
    assert!(
        project
            .project_runtime
            .index()
            .existing_pool(&project.key(&gone))
            .await
            .is_some()
    );

    let refs = project.space_refs();
    let remaining = refs
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["id"] != gone.as_str())
        .cloned()
        .collect::<Vec<_>>();
    project.write_spaces(serde_json::Value::Array(remaining));

    let (change, effects) = project.pick_up().await;
    let rebuild = effects.rebuilt();
    assert_eq!(change.removed, vec![gone.clone()]);
    assert!(change.added.is_empty() && change.changed.is_empty());
    assert_eq!(
        effects.events(),
        [("space:removed".to_string(), gone.clone())]
    );
    assert_eq!(effects.commit_requests(), 0);
    assert!(
        project
            .project_runtime
            .index()
            .existing_pool(&project.key(&gone))
            .await
            .is_none()
    );
    assert!(!project.routine_keys().await.contains(&project.key(&gone)));
    // The folder is content of the root again.
    assert!(rebuild.contains(&project.root_key()));
    assert!(
        project
            .pages(&project.root_key())
            .await
            .contains(&"gone/page.md".to_string())
    );

    // A Space whose folder disappeared stops being served until it returns.
    std::fs::remove_dir_all(project.root.join("lost")).unwrap();
    let (change, effects) = project.pick_up().await;
    assert_eq!(change.changed.len(), 1);
    assert_eq!(change.changed[0].new, SpaceStatus::Broken);
    assert_eq!(
        effects.events(),
        [("space:status_changed".to_string(), lost.clone())]
    );
    assert_eq!(*effects.unready.lock().unwrap(), [project.key(&lost)]);
    assert!(
        project
            .project_runtime
            .index()
            .existing_pool(&project.key(&lost))
            .await
            .is_none()
    );
    assert!(!project.routine_keys().await.contains(&project.key(&lost)));

    // A config in the middle of a merge closes nothing.
    let config_path = project.root.join(".svode/config.json");
    let good_config = std::fs::read(&config_path).unwrap();
    std::fs::write(&config_path, "<<<<<<< ours\n{\"name\":\"Root\"}\n=======\n").unwrap();
    let effects = Recorded::default();
    assert!(
        project
            .project_runtime
            .reconcile_spaces(&effects, &project.root, true)
            .await
            .is_err()
    );
    assert!(effects.events().is_empty() && effects.rebuilt().is_empty());
    assert!(
        project
            .project_runtime
            .index()
            .existing_pool(&project.key(&kept))
            .await
            .is_some()
    );
    assert!(project.routine_keys().await.contains(&project.key(&kept)));

    std::fs::write(config_path, good_config).unwrap();
    project.create("after-pull", SpaceGitType::Inline).await;
    project
        .project_runtime
        .refresh_after_root_pull(&effects, &project.root)
        .await
        .unwrap();
    project.rebuild(&effects).await;
    assert_eq!(effects.events().len(), 1);
    assert_eq!(effects.events()[0].0, "space:added");
    assert!(
        project
            .project_runtime
            .index()
            .spaces_change(&project.root)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn the_windows_own_creation_applies_once_and_commits_once() {
    let project = Project::new(structural()).await;
    project.open().await;

    // The command: the operation, its reconciliation and its commit.
    let id = project.create("clients", SpaceGitType::Inline).await;
    let (change, effects) = project.reconcile_own().await;
    assert_eq!(change.added.len(), 1);
    assert!(effects.rebuilt().contains(&project.key(&id)));
    assert_eq!(effects.events(), [("space:added".to_string(), id.clone())]);
    // The command makes its commit itself, not as a pickup.
    assert_eq!(effects.commit_requests(), 0);
    assert_eq!(
        project
            .service()
            .commit_space_creations(&project.root)
            .await
            .unwrap(),
        1
    );

    // The watcher observes the same config: no rebuild, no event, no
    // pickup commit, and a commit attempt finds nothing to commit.
    let (again, effects) = project.pick_up().await;
    assert!(again.is_empty());
    assert!(effects.rebuilt().is_empty());
    assert!(effects.events().is_empty());
    assert_eq!(effects.commit_requests(), 0);
    assert_eq!(
        project
            .service()
            .commit_space_creations(&project.root)
            .await
            .unwrap(),
        0
    );
    assert_eq!(project.subjects(), ["Add inline space clients", "Base"]);
}

/// The Tauri-free part of a Space created through the MCP bridge: the
/// shared `create_space` capability, then the same reconciliation and
/// commit the dialog command runs (`commands::space::space_created`, which
/// the bridge host calls for a project a window has open): the pool of the
/// new Space opens, `space:added` names it, and the creation commit lands
/// once with only its paths.
#[tokio::test]
async fn a_space_created_through_the_bridge_capability_is_followed_like_the_windows_own() {
    let project = Project::new(structural()).await;
    project.open().await;

    let host = svode_tools::standalone::StandaloneHost::new("test");
    let root = project.root.to_string_lossy().to_string();
    let target = svode_tools::host::RequestTarget {
        project_path: root.clone(),
        default_space_id: None,
        default_space_path: root,
        routine_caller: None,
    };
    let result = svode_tools::dispatch::call_tool(
        &host,
        Some(&target),
        "create_space",
        serde_json::json!({ "name": "Clients", "folder": "clients" }),
    )
    .await;
    assert!(!result.is_error, "{:?}", result.structured_content);
    let structured = result.structured_content.unwrap();
    let id = structured["space"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        structured["repositories"][0]["commit"],
        serde_json::json!({ "by": "desktop", "message": "Add inline space clients" })
    );
    assert_eq!(
        project.subjects(),
        ["Base"],
        "the capability commits nothing"
    );

    let (change, effects) = project.reconcile_own().await;
    assert_eq!(change.added.len(), 1);
    assert_eq!(effects.events(), [("space:added".to_string(), id.clone())]);
    assert!(
        project
            .project_runtime
            .index()
            .existing_pool(&project.key(&id))
            .await
            .is_some()
    );
    assert!(project.routine_keys().await.contains(&project.key(&id)));
    assert_eq!(
        project
            .service()
            .commit_space_creations(&project.root)
            .await
            .unwrap(),
        1
    );
    assert_eq!(project.subjects(), ["Add inline space clients", "Base"]);
    let committed = project.committed("HEAD");
    for path in [".svode/config.json", "clients/README.md"] {
        assert!(committed.contains(&path.to_string()), "{committed:?}");
    }
    assert!(committed.iter().all(|path| path.starts_with("clients/")
        || path == ".svode/config.json"
        || path == ".gitignore"));
}

#[tokio::test]
async fn a_picked_up_inline_space_gets_one_creation_commit_by_the_structural_flag() {
    for (policy, commits) in [(structural(), 1), (GitUserPolicy::default(), 0)] {
        let project = Project::new(policy).await;
        project.open().await;
        // Unrelated staged and unstaged changes of the root stay out.
        std::fs::write(project.root.join("staged.md"), "# Staged\n").unwrap();
        git(&project.root, &["add", "staged.md"]);
        std::fs::write(project.root.join("note.md"), "# Changed\n").unwrap();

        project.create("ext", SpaceGitType::Inline).await;
        let (change, effects) = project.pick_up().await;
        assert_eq!(change.added.len(), 1);
        // The pickup asks for the creation commit; the window runs it.
        assert_eq!(*effects.commits.lock().unwrap(), [project.root.clone()]);
        let service = project.service();
        assert_eq!(
            service.commit_space_creations(&project.root).await.unwrap(),
            commits
        );

        // A second pickup of the same Space commits nothing more.
        let (again, effects) = project.pick_up().await;
        assert!(again.added.is_empty());
        assert_eq!(effects.commit_requests(), 0);
        assert_eq!(
            service.commit_space_creations(&project.root).await.unwrap(),
            0
        );

        if commits == 0 {
            assert_eq!(project.subjects(), ["Base"]);
            continue;
        }
        assert_eq!(project.subjects(), ["Add inline space ext", "Base"]);
        assert_eq!(
            project.committed("HEAD"),
            [
                ".gitignore",
                ".svode/config.json",
                "ext/.svode/config.json",
                "ext/README.md",
            ]
        );
        let staged = git(&project.root, &["diff", "--cached", "--name-only"]);
        assert_eq!(staged.trim(), "staged.md");
    }
}

#[tokio::test]
async fn a_space_created_while_the_project_was_closed_commits_at_opening_before_its_pages() {
    let project = Project::new(GitUserPolicy {
        auto_commit_content: true,
        ..structural()
    })
    .await;
    project.create("ext", SpaceGitType::Inline).await;
    std::fs::write(project.root.join("ext/page.md"), "# Page\n").unwrap();

    // Opening: the runtime serves the Space at once, and the creation
    // commit runs for it.
    project.open().await;
    assert!(
        project
            .project_runtime
            .index()
            .spaces_change(&project.root)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        project
            .service()
            .commit_space_creations(&project.root)
            .await
            .unwrap(),
        1
    );

    // The page becomes a version after its Space is registered.
    let result = close(
        &project.runtime,
        project.host.as_ref(),
        &project.root,
        &Closing::all(Duration::from_secs(60)),
        MessageLanguage::En,
    )
    .await
    .unwrap();
    assert!(
        matches!(result, AutoVersions::Done { commits: 1, .. }),
        "{result:?}"
    );
    let subjects = project.subjects();
    assert_eq!(subjects[1..], ["Add inline space ext", "Base"]);
    assert!(
        project
            .committed("HEAD")
            .contains(&"ext/page.md".to_string())
    );
    assert!(
        !project
            .committed("HEAD~1")
            .contains(&"ext/page.md".to_string())
    );
}

#[tokio::test]
async fn short_read_finishes_during_handover_and_other_project_keeps_its_stores() {
    let first = Project::new(GitUserPolicy::default()).await;
    let second = Project::new(GitUserPolicy::default()).await;
    let runtime = &first.project_runtime;
    let effects = Recorded::default();
    let lease = runtime
        .sessions()
        .get_or_create(&first.root, runtime.index())
        .await
        .unwrap();
    lease.open_project(&first.root).await.unwrap();
    let first_key = first.root_key();
    lease
        .prepare_index(std::slice::from_ref(&first_key))
        .await
        .unwrap();
    let short_pool = lease.index().existing_pool(&first_key).await.unwrap();

    let open = runtime.open_project(&effects, &first.root);
    let finish_read = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !runtime.index().is_project_open(&first.root).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the served cache is registered before the short lease ends");
        assert!(!short_pool.is_closed());
        assert!(
            runtime
                .sessions()
                .get_or_create(&first.root, runtime.index())
                .await
                .is_none()
        );
        runtime.open_project(&effects, &second.root).await.unwrap();
        let page = sqlx::query_scalar::<_, String>(
            "SELECT file_path FROM pages WHERE file_path = 'note.md'",
        )
        .fetch_one(&short_pool)
        .await
        .unwrap();
        assert_eq!(page, "note.md");
        drop(lease);
    };
    let (opened, ()) = tokio::join!(open, finish_read);
    opened.unwrap();
    assert!(short_pool.is_closed());

    let second_key = second.root_key();
    let second_index = runtime.index().existing_pool(&second_key).await.unwrap();
    let second_routines = runtime
        .routines()
        .get_or_create(&second_key, &second.root)
        .await
        .unwrap();

    runtime.close_project(&effects, &first.root, false).await;
    assert!(runtime.index().existing_pool(&first_key).await.is_none());
    assert!(
        runtime
            .routines()
            .open_keys_for_project(&first.root)
            .await
            .is_empty()
    );
    assert_eq!(runtime.project_for_path(&first.root), None);
    assert_eq!(
        runtime.project_for_path(&second.root),
        Some(second.root.clone())
    );
    assert!(!second_index.is_closed());
    assert!(!second_routines.is_closed());

    runtime.close_all(&effects).await;
    assert!(second_index.is_closed());
    assert!(second_routines.is_closed());
}

/// A host that allows every mutation and delivers nothing.
pub(crate) struct QuietHost;

impl svode_core::git::transfer::TransferObserver for QuietHost {}

impl GitHost for QuietHost {
    fn authorize_repository<'a>(&'a self, _: &'a Path) -> HostFuture<'a, Result<(), GitError>> {
        Box::pin(async { Ok(()) })
    }

    fn authorize_paths<'a>(&'a self, _: Vec<PathBuf>) -> HostFuture<'a, Result<(), GitError>> {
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

    fn publish_commit(&self, _: &Path, _: &Path) {}

    fn schedule_auto_sync(&self, _: &Path) {}

    fn publish_sync_state(
        &self,
        _: &Path,
        _: bool,
        _: bool,
        _: Option<&SyncReport>,
        _: Option<&SharedError>,
    ) {
    }

    fn publish_publication(&self, _: &Path, _: &str, _: Option<&ParentPublication>) {}
}

// The prepared composition is deliberately selected only in this isolated
// fixture. The real OS claim and common project/index/store owners are used.
struct PreparedProject {
    _temp: tempfile::TempDir,
    root: PathBuf,
    owner: crate::local::LocalOwner,
    runtime: ProjectRuntime,
    host: Recorded,
}

impl PreparedProject {
    fn new(protected: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let config = temp.path().join("cfg");
        let runtime_host = crate::identity::RuntimeHost::open(&config).unwrap();
        let owner = crate::local::LocalOwner::elect_for_test(&runtime_host).unwrap();
        let fixture = Self {
            _temp: temp,
            root,
            owner,
            runtime: if protected {
                ProjectRuntime::prepared_routines()
            } else {
                ProjectRuntime::default()
            },
            host: Recorded::default(),
        };
        fixture.configure(&[("child", "alpha"), ("missing", "absent")]);
        fixture.child("alpha");
        fixture
    }

    fn configure(&self, spaces: &[(&str, &str)]) {
        let spaces = spaces
            .iter()
            .map(|(id, path)| serde_json::json!({ "id": id, "path": path }))
            .collect::<Vec<_>>();
        Self::write_config(
            &self.root,
            serde_json::json!({"name": "Root", "spaces": spaces}),
        );
    }

    fn child(&self, folder: &str) {
        Self::write_config(&self.root.join(folder), serde_json::json!({"name": folder}));
    }

    fn write_config(dir: &Path, config: serde_json::Value) {
        std::fs::create_dir_all(dir.join(".svode")).unwrap();
        std::fs::write(dir.join(".svode/config.json"), config.to_string()).unwrap();
    }

    fn key(&self, space: Option<&str>) -> IndexKey {
        match space {
            None => IndexKey::Root(self.root.clone()),
            Some(id) => IndexKey::Space {
                project: self.root.clone(),
                space_id: id.into(),
            },
        }
    }

    async fn open(&self) {
        let claim = self.owner.claim_project(&self.root).unwrap();
        self.runtime
            .open_claimed_project(&self.host, &self.root, claim)
            .await
            .unwrap();
        self.runtime.await_index_tasks().await;
    }

    async fn reader_when_ready(&self, key: &IndexKey, path: &Path) -> sqlx::SqlitePool {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let ready = self.runtime.index().is_project_open(&self.root).await
                    && self
                        .runtime
                        .index()
                        .key_for_project_space_id(
                            &self.root,
                            IndexRuntimeState::space_id_for_key(key).as_deref(),
                        )
                        .await
                        .is_ok()
                    && self
                        .runtime
                        .index()
                        .dir_for_key(key)
                        .await
                        .is_ok_and(|dir| dir == path);
                if ready {
                    return self
                        .runtime
                        .index_updates()
                        .routines_pool(self.runtime.index(), key)
                        .await
                        .unwrap();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn prepared_routine_store_first_index_reader_claimed_ready_and_retarget() {
    use svode_core::routines::{authority, storage};

    let fixture = PreparedProject::new(true);
    let root = fixture.key(None);
    let child = fixture.key(Some("child"));
    let alpha = fixture.root.join("alpha");
    // Unclaimed and unready callers cannot initialize a protected owner.
    assert!(
        fixture
            .runtime
            .routines()
            .get_or_create(&root, &fixture.root)
            .await
            .is_err()
    );
    assert!(
        fixture
            .runtime
            .open_project(&fixture.host, &fixture.root)
            .await
            .is_err()
    );
    assert!(!storage::database_path(&fixture.root).exists());
    let foreign = fixture.owner.claim_project(&alpha).unwrap();
    assert!(
        fixture
            .runtime
            .open_claimed_project(&fixture.host, &fixture.root, foreign)
            .await
            .is_err()
    );

    let ((), root_read, child_read) = tokio::join!(
        fixture.open(),
        fixture.reader_when_ready(&root, &fixture.root),
        fixture.reader_when_ready(&child, &alpha),
    );
    let stores = fixture.runtime.routines();
    let root_verified = stores
        .reopen_current_verified(&root, &fixture.root)
        .await
        .unwrap();
    let alpha_verified = stores
        .reopen_current_verified(&child, &alpha)
        .await
        .unwrap();
    assert!(!authority::read_key(&fixture.root, "root").unwrap());
    assert!(stores.get_or_create(&child, &fixture.root).await.is_err());
    assert!(
        stores
            .get_or_create(&fixture.key(Some("missing")), &fixture.root.join("absent"))
            .await
            .is_err()
    );
    assert!(
        stores
            .get_or_create(&fixture.key(Some("unknown")), &alpha)
            .await
            .is_err()
    );

    // New child: the index reader and reconciliation race for its cold open.
    fixture.child("beta");
    let beta = fixture.root.join("beta");
    let added = fixture.key(Some("new"));
    fixture.configure(&[("child", "alpha"), ("missing", "absent"), ("new", "beta")]);
    let (change, beta_read) = tokio::join!(
        fixture
            .runtime
            .reconcile_spaces(&fixture.host, &fixture.root, true),
        fixture.reader_when_ready(&added, &beta),
    );
    assert_eq!(change.unwrap().added.len(), 1);
    let beta_verified = stores.reopen_current_verified(&added, &beta).await.unwrap();
    fixture.runtime.await_index_tasks().await;

    // Same ID, different folder. Old exact source must retire BEFORE the
    // ready mapping allows any new first reader.
    fixture.child("gamma");
    let gamma = fixture.root.join("gamma");
    fixture.configure(&[("child", "gamma"), ("missing", "absent"), ("new", "beta")]);
    let (change, gamma_read) = tokio::join!(
        fixture
            .runtime
            .reconcile_spaces(&fixture.host, &fixture.root, true),
        fixture.reader_when_ready(&child, &gamma),
    );
    let change = change.unwrap();
    assert_eq!(change.removed, vec!["child"]);
    assert_eq!(change.added[0].folder, "gamma");
    assert!(child_read.is_closed() && alpha_verified.is_closed());
    assert!(storage::database_path(&alpha).exists());
    let gamma_verified = stores
        .reopen_current_verified(&child, &gamma)
        .await
        .unwrap();
    assert!(stores.get_or_create(&child, &alpha).await.is_err());
    assert!(!root_read.is_closed() && !beta_read.is_closed());
    // Even the legacy keep flag cannot outlive the protected actual claim.
    fixture
        .runtime
        .close_project(&fixture.host, &fixture.root, true)
        .await;
    assert!(
        root_read.is_closed()
            && root_verified.is_closed()
            && beta_read.is_closed()
            && beta_verified.is_closed()
            && gamma_read.is_closed()
            && gamma_verified.is_closed()
    );
    assert!(stores.get_or_create(&root, &fixture.root).await.is_err());
}

#[tokio::test]
async fn prepared_routine_store_lost_corrupt_and_embedded_refusal() {
    use svode_core::routines::{authority, storage};

    let fixture = PreparedProject::new(true);
    let alpha = fixture.root.join("alpha");
    let embedded_host =
        crate::identity::RuntimeHost::open(&fixture._temp.path().join("embedded")).unwrap();
    let embedded = crate::local::LocalOwner::embedded(&embedded_host).unwrap();
    let claim = embedded.claim_project(&fixture.root).unwrap();
    assert!(
        fixture
            .runtime
            .open_claimed_project(&fixture.host, &fixture.root, claim)
            .await
            .is_err()
    );
    assert!(!storage::database_path(&fixture.root).exists());

    authority::mark_storage_ready(&fixture.root).unwrap();
    authority::set_key(&fixture.root, "root", true).unwrap();
    std::fs::write(storage::database_path(&alpha), b"corrupt previous store").unwrap();
    fixture.open().await;
    for (key, dir) in [
        (fixture.key(None), &fixture.root),
        (fixture.key(Some("child")), &alpha),
    ] {
        let pool = fixture
            .runtime
            .index_updates()
            .routines_pool(fixture.runtime.index(), &key)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&pool)
                .await
                .unwrap(),
            1
        );
        assert!(authority::recovery_required(dir).unwrap());
        assert!(!authority::read_key(dir, "root").unwrap());
        assert!(
            fixture
                .runtime
                .routines()
                .prepare_verified_initial(&key, dir)
                .await
                .is_err()
        );
        assert!(
            fixture
                .runtime
                .routines()
                .reopen_current_verified(&key, dir)
                .await
                .is_err()
        );
    }
    fixture
        .runtime
        .close_project(&fixture.host, &fixture.root, false)
        .await;
    fixture.open().await;
    assert!(
        fixture
            .runtime
            .routines()
            .reopen_current_verified(&fixture.key(None), &fixture.root)
            .await
            .is_err()
    );
    fixture.runtime.close_all(&fixture.host).await;
}

#[tokio::test]
async fn prepared_routine_store_ordinary_default_retarget_parity() {
    use svode_core::routines::storage;
    let fixture = PreparedProject::new(false);
    fixture.open().await;
    let child = fixture.key(Some("child"));
    let alpha = fixture.root.join("alpha");
    let pool = fixture
        .runtime
        .index_updates()
        .routines_pool(fixture.runtime.index(), &child)
        .await
        .unwrap();
    // Ordinary first-create behavior stays unverified.
    assert!(
        fixture
            .runtime
            .routines()
            .prepare_verified_initial(&child, &alpha)
            .await
            .is_err()
    );
    fixture.child("gamma");
    let gamma = fixture.root.join("gamma");
    fixture.configure(&[("child", "gamma")]);
    fixture
        .runtime
        .reconcile_spaces(&fixture.host, &fixture.root, true)
        .await
        .unwrap();
    fixture.runtime.await_index_tasks().await;
    assert!(pool.is_closed());
    assert!(storage::database_path(&alpha).exists() && storage::database_path(&gamma).exists());
    let new = fixture
        .runtime
        .index_updates()
        .routines_pool(fixture.runtime.index(), &child)
        .await
        .unwrap();
    assert!(
        fixture
            .runtime
            .routines()
            .prepare_verified_initial(&child, &gamma)
            .await
            .is_err()
    );
    fixture.runtime.close_all(&fixture.host).await;
    assert!(new.is_closed());
}
