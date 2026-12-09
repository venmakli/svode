//! The shared dispatch runs on a host without Tauri against a real
//! `svode-core` fixture project. This proves the host seam, not a headless
//! capability.

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sqlx::SqlitePool;
use svode_core::actors::resolver::ActorCatalogState;
use svode_core::attachments::import::{LfsReadiness, ManagedImportDelivery};
use svode_core::git::access::{RepositoryAccessSnapshot, RepositoryAccessStatus};
use svode_core::git::cli::GitCli;
use svode_core::git::state::GitRuntime;
use svode_core::index::IndexKey;
use svode_core::index::reindex::full_reindex;
use svode_core::index::resolver::SpaceStatus;
use svode_core::index::state::IndexRuntimeState;
use svode_core::index::update::IndexUpdateState;
use svode_core::page::nonce::WriteNonceRegistry;
use svode_core::routines::model::{
    ResolvedRoutineOwner, RoutineDispatchResult, RoutineLiveEvidence, RoutineOwnerDescriptor,
};
use svode_core::routines::store_state::RoutineStoreState;
use svode_core::storage::config::AssetsSpaceConfig;
use svode_core::storage::connection::LfsNotReady;
use svode_core::system_path::user_facing_path;
use svode_tools::catalog;
use svode_tools::dispatch::{call_tool, check_tool, served_definitions};
use svode_tools::error::ToolError;
use svode_tools::host::{
    ContentRelocation, MutationRuntime, ReadRuntime, RequestTarget, RoutineCaller, RoutineRunner,
    RoutineRuntime, ToolHost,
};
use svode_tools::result::ToolCallResult;

const FIRST_SLICE_TOOLS: [&str; 10] = [
    "get_project_info",
    "list_spaces",
    "list_pages",
    "list_collections",
    "read_page",
    "read_space_readme",
    "read_collection_readme",
    "read_collection_item",
    "get_svode_guide",
    "validate_app_manifest",
];

struct FixtureHost {
    served: Option<Vec<&'static str>>,
    pool: Option<SqlitePool>,
    pool_keys: Mutex<Vec<IndexKey>>,
    deny_mutations: bool,
    denied_repositories: Mutex<Vec<PathBuf>>,
    authorized: Mutex<Vec<PathBuf>>,
    inspected: Mutex<Vec<PathBuf>>,
    lfs_ready: Option<bool>,
    lfs_probes: Mutex<Vec<PathBuf>>,
    deliveries: Mutex<Vec<ManagedImportDelivery>>,
    routine_invalidations: Mutex<Vec<RoutineOwnerDescriptor>>,
    relocations: Mutex<Vec<Value>>,
    runner: Option<FixtureRunner>,
    routines: Arc<RoutineStoreState>,
    index: IndexRuntimeState,
    updates: IndexUpdateState<'static>,
    nonces: WriteNonceRegistry,
    actors: ActorCatalogState,
    git: GitRuntime,
}

impl FixtureHost {
    fn new(pool: Option<SqlitePool>) -> Self {
        let routines = Arc::new(RoutineStoreState::new());
        Self {
            served: None,
            pool,
            pool_keys: Mutex::new(Vec::new()),
            deny_mutations: false,
            denied_repositories: Mutex::new(Vec::new()),
            authorized: Mutex::new(Vec::new()),
            inspected: Mutex::new(Vec::new()),
            lfs_ready: None,
            lfs_probes: Mutex::new(Vec::new()),
            deliveries: Mutex::new(Vec::new()),
            routine_invalidations: Mutex::new(Vec::new()),
            relocations: Mutex::new(Vec::new()),
            runner: Some(FixtureRunner::default()),
            updates: IndexUpdateState::new(routines.clone()),
            routines,
            index: IndexRuntimeState::default(),
            nonces: WriteNonceRegistry::new(),
            actors: ActorCatalogState::new(),
            git: GitRuntime::new(),
        }
    }

    fn denying_mutations() -> Self {
        Self {
            deny_mutations: true,
            ..Self::new(None)
        }
    }

    fn authorized(&self) -> Vec<PathBuf> {
        self.authorized.lock().unwrap().clone()
    }

    fn serving(served: &[&'static str]) -> Self {
        Self {
            served: Some(served.to_vec()),
            ..Self::new(None)
        }
    }

    fn without_runner() -> Self {
        Self {
            runner: None,
            ..Self::new(None)
        }
    }

    fn runs(&self) -> Vec<(String, String, String)> {
        self.runner
            .as_ref()
            .map(|runner| runner.runs.lock().unwrap().clone())
            .unwrap_or_default()
    }
}

/// Stand-in for the host Routine execution owner: records the launch it
/// was handed and reports it as started. Routine execution is a host effect,
/// so the fixture replaces only this step.
#[derive(Default)]
struct FixtureRunner {
    runs: Mutex<Vec<(String, String, String)>>,
}

impl RoutineRunner for FixtureRunner {
    fn run(
        &self,
        owner: ResolvedRoutineOwner,
        routine_id: String,
        expected_fingerprint: String,
    ) -> Pin<Box<dyn Future<Output = Result<RoutineDispatchResult, ToolError>> + Send + '_>> {
        self.runs.lock().unwrap().push((
            owner.descriptor.owner_path.clone(),
            routine_id.clone(),
            expected_fingerprint,
        ));
        Box::pin(async move {
            Ok(RoutineDispatchResult::Started {
                routine_id,
                routine_run_id: "run-fixture".to_string(),
                launch_id: "launch-fixture".to_string(),
                agent_session_id: "agent:fixture".to_string(),
                source_session_id: None,
            })
        })
    }
}

impl ToolHost for FixtureHost {
    fn version(&self) -> &str {
        "9.9.9-fixture"
    }

    fn serves_tool(&self, name: &str) -> bool {
        self.served
            .as_ref()
            .is_none_or(|served| served.contains(&name))
    }

    async fn index_pool(&self, key: &IndexKey, _space_path: &Path) -> Option<SqlitePool> {
        self.pool_keys.lock().unwrap().push(key.clone());
        match &self.pool {
            Some(pool) => Some(pool.clone()),
            None => self.index.existing_pool(key).await,
        }
    }

    async fn repository_access(
        &self,
        space_path: &Path,
    ) -> Result<RepositoryAccessSnapshot, ToolError> {
        self.inspected
            .lock()
            .unwrap()
            .push(space_path.to_path_buf());
        if space_path.ends_with("child") {
            return Err(ToolError::new("GIT_NOT_FOUND", "Git not found"));
        }
        Ok(RepositoryAccessSnapshot {
            repository_id: "fixture".to_string(),
            generation: 1,
            status: RepositoryAccessStatus::Local,
            reason: None,
            checked_at: None,
            expires_at: None,
            last_known_status: None,
        })
    }

    async fn require_mutation_access(&self, repository: &Path) -> Result<(), ToolError> {
        self.authorized
            .lock()
            .unwrap()
            .push(repository.to_path_buf());
        if self.deny_mutations {
            return Err(ToolError::new(
                "REPOSITORY_ACCESS_DENIED",
                "Repository access denied: status=read_only",
            ));
        }
        if self
            .denied_repositories
            .lock()
            .unwrap()
            .iter()
            .any(|denied| denied == repository)
        {
            return Err(svode_core::git::GitError::RepositoryAccessDenied {
                repository_id: format!("id-{}", repository.display()),
                status: "read_only".to_string(),
                reason: "none".to_string(),
            }
            .into());
        }
        Ok(())
    }

    fn read_runtime(&self) -> ReadRuntime<'_> {
        ReadRuntime {
            index: &self.index,
            actors: &self.actors,
            git: &self.git,
        }
    }

    fn mutation_runtime(&self) -> MutationRuntime<'_> {
        MutationRuntime {
            index: &self.index,
            updates: &self.updates,
            nonces: &self.nonces,
        }
    }

    fn lfs_readiness(&self) -> Option<&dyn LfsReadiness> {
        self.lfs_ready.map(|_| self as &dyn LfsReadiness)
    }

    fn deliver_managed_import(&self, delivery: &ManagedImportDelivery) {
        self.deliveries.lock().unwrap().push(delivery.clone());
    }

    fn content_relocating(&self, space: &Path) {
        self.relocations
            .lock()
            .unwrap()
            .push(json!({ "started": space }));
    }

    fn content_relocated(&self, space: &Path, relocations: &[ContentRelocation]) {
        self.relocations
            .lock()
            .unwrap()
            .push(json!({ "finished": space, "relocations": relocations }));
    }

    fn routine_runtime(&self) -> Result<RoutineRuntime<'_>, ToolError> {
        Ok(RoutineRuntime {
            stores: &self.routines,
            live_evidence: RoutineLiveEvidence::default(),
        })
    }

    fn deliver_routine_invalidation(&self, owner: &ResolvedRoutineOwner) {
        self.routine_invalidations
            .lock()
            .unwrap()
            .push(owner.descriptor.clone());
    }

    fn routine_runner(&self) -> Option<&dyn RoutineRunner> {
        self.runner
            .as_ref()
            .map(|runner| runner as &dyn RoutineRunner)
    }
}

impl LfsReadiness for FixtureHost {
    fn lfs_ready<'a>(
        &'a self,
        repo_dir: &'a Path,
        _config: &'a AssetsSpaceConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), LfsNotReady>> + Send + 'a>> {
        self.lfs_probes.lock().unwrap().push(repo_dir.to_path_buf());
        let ready = self.lfs_ready.unwrap_or(false);
        Box::pin(async move {
            ready
                .then_some(())
                .ok_or_else(|| LfsNotReady::LfsToolingUnavailable {
                    detail: "git-lfs is not installed".to_string(),
                })
        })
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    project: PathBuf,
}

const SOURCES: [(&str, &str); 7] = [
    ("README.md", "---\ntitle: Project\n---\nOwner body\n"),
    ("leaf.md", "---\ntitle: Leaf\n---\nLeaf body\n"),
    ("folder/README.md", "---\ntitle: Folder\n---\nFolder body\n"),
    (
        "tasks/README.md",
        "---\ntitle: Tasks\n---\nCollection body\n",
    ),
    ("tasks/item.md", "---\ntitle: [malformed\n---\nItem body\n"),
    ("child/README.md", "---\ntitle: Child\n---\nChild owner\n"),
    ("child/note.md", "---\ntitle: Note\n---\nChild note\n"),
];

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project").canonicalize_or_create();
    write(
        &project.join(".svode/config.json"),
        &json!({
            "name": "Project",
            "icon": "P",
            "description": "Root project",
            "spaces": [
                { "id": "child", "path": "child", "repo": null },
                { "id": "missing", "path": "missing", "repo": "https://example.invalid/missing.git" }
            ]
        })
        .to_string(),
    );
    write(
        &project.join("child/.svode/config.json"),
        &json!({ "name": "Child", "icon": "C" }).to_string(),
    );
    write(
        &project.join("tasks/schema.yaml"),
        "columns: []\nviews: []\n",
    );
    for (path, source) in SOURCES {
        write(&project.join(path), source);
    }
    let outside = temp.path().join("outside");
    write(&outside.join("secret.md"), "secret");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, project.join("link")).unwrap();
    Fixture {
        _temp: temp,
        project,
    }
}

trait CanonicalizeOrCreate {
    fn canonicalize_or_create(self) -> PathBuf;
}

impl CanonicalizeOrCreate for PathBuf {
    fn canonicalize_or_create(self) -> PathBuf {
        fs::create_dir_all(&self).unwrap();
        self.canonicalize().unwrap()
    }
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn root_target(fixture: &Fixture) -> RequestTarget {
    RequestTarget {
        project_path: fixture.project.to_string_lossy().to_string(),
        default_space_id: None,
        default_space_path: fixture.project.to_string_lossy().to_string(),
        routine_caller: None,
    }
}

fn child_target(fixture: &Fixture) -> RequestTarget {
    RequestTarget {
        default_space_id: Some("child".to_string()),
        default_space_path: fixture.project.join("child").to_string_lossy().to_string(),
        ..root_target(fixture)
    }
}

async fn dated_pool() -> SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE pages (file_path TEXT PRIMARY KEY, created TEXT, updated TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    for (path, _) in SOURCES {
        sqlx::query("INSERT INTO pages VALUES (?, 'indexed-created', 'indexed-updated')")
            .bind(path)
            .execute(&pool)
            .await
            .unwrap();
    }
    pool
}

fn structured(result: &ToolCallResult) -> &Value {
    assert!(!result.is_error, "{:?}", result.structured_content);
    result.structured_content.as_ref().unwrap()
}

fn error_code(result: &ToolCallResult) -> String {
    assert!(result.is_error, "{:?}", result.structured_content);
    result.structured_content.as_ref().unwrap()["error"]["code"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn served_catalog_is_filtered_by_host_declaration_and_capabilities() {
    let host = FixtureHost::new(None);
    assert_eq!(served_definitions(&host).len(), 59);
    assert_eq!(catalog::definitions().len(), 63);
    // Creating a Space or a Project needs the Git host of the host.
    for name in ["create_space", "create_project"] {
        assert_eq!(check_tool(&host, name).unwrap_err().code, "UNKNOWN_TOOL");
    }

    let limited = FixtureHost::serving(&FIRST_SLICE_TOOLS);
    let names = served_names(&limited);
    assert_eq!(names.len(), FIRST_SLICE_TOOLS.len());
    assert!(!names.contains(&"run_routine".to_string()));
    assert_eq!(
        check_tool(&limited, "run_routine").unwrap_err().code,
        "UNKNOWN_TOOL"
    );
    assert_eq!(
        check_tool(&host, "legacy_tool").unwrap_err().code,
        "UNKNOWN_TOOL"
    );
}

fn served_names(host: &FixtureHost) -> Vec<String> {
    served_definitions(host)
        .into_iter()
        .map(|definition| definition.name.to_string())
        .collect()
}

#[tokio::test]
async fn project_and_space_reads_use_the_frozen_target() {
    let fixture = fixture();
    let host = FixtureHost::new(None);
    let target = child_target(&fixture);
    let child = fixture.project.join("child");
    let missing = fixture.project.join("missing");

    let info = call_tool(&host, Some(&target), "get_project_info", json!({})).await;
    let info = structured(&info);
    assert_eq!(info["projectName"], "Project");
    assert_eq!(info["projectPath"], user_facing_path(&fixture.project));
    assert_eq!(info["activeSpacePath"], user_facing_path(&child));
    assert_eq!(info["rootSpaceId"], "root");
    assert_eq!(info["activeSpaceId"], "child");
    assert_eq!(info["activeMcpSpaceId"], "child");
    assert_eq!(info["capabilities"]["autocommit"], false);

    let spaces = call_tool(&host, Some(&target), "list_spaces", json!({})).await;
    let spaces = structured(&spaces)["spaces"].as_array().unwrap().clone();
    let summary = spaces
        .iter()
        .map(|space| {
            (
                space["id"].as_str().unwrap(),
                space["status"].as_str().unwrap(),
                space["kind"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        summary,
        vec![
            ("root", "ready", "root"),
            ("child", "ready", "child"),
            ("missing", "missing", "child")
        ]
    );
    assert_eq!(spaces[0]["icon"], "P");
    assert_eq!(spaces[0]["description"], "Root project");
    assert_eq!(spaces[0]["hasSpaces"], true);
    assert_eq!(spaces[0]["repositoryAccess"]["status"], "local");
    assert_eq!(spaces[0]["repositoryAccessDiagnostic"], Value::Null);
    assert_eq!(spaces[1]["name"], "Child");
    assert_eq!(spaces[1]["repositoryAccess"], Value::Null);
    assert_eq!(
        spaces[1]["repositoryAccessDiagnostic"]["code"],
        "GIT_NOT_FOUND"
    );
    assert_eq!(spaces[1]["lfsState"], "n/a");
    assert_eq!(spaces[1]["lastOpened"], Value::Null);
    assert_eq!(spaces[2]["name"], "missing");
    assert_eq!(spaces[1]["addressing"]["nullBehavior"], "active-default");
    assert_eq!(spaces[0]["path"], user_facing_path(&fixture.project));
    assert_eq!(spaces[1]["path"], user_facing_path(&child));
    assert_eq!(spaces[2]["path"], user_facing_path(&missing));
    assert_eq!(
        host.inspected.lock().unwrap().iter().collect::<Vec<_>>(),
        [&fixture.project, &child, &missing].repeat(2),
    );
}

#[tokio::test]
async fn public_project_paths_format_a_verbatim_unc_address_without_opening_it() {
    let fixture = fixture();
    let host = FixtureHost::new(None);
    let mut target = child_target(&fixture);
    target.default_space_path = r"\\?\UNC\server\share\Child Space".into();
    let result = call_tool(&host, Some(&target), "get_project_info", json!({})).await;
    assert_eq!(
        structured(&result)["activeSpacePath"],
        r"\\server\share\Child Space"
    );
}

#[tokio::test]
async fn native_content_reads_keep_owner_roles_dates_and_sources() {
    let fixture = fixture();
    let host = FixtureHost::new(Some(dated_pool().await));
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);

    let page = call("read_page", json!({ "path": "leaf.md" })).await;
    let page = &structured(&page)["page"];
    assert_eq!(page["body"], "Leaf body\n");
    assert_eq!(page["meta"]["created"], "indexed-created");
    assert_eq!(page["meta"]["updated"], "indexed-updated");

    let readme = call("read_space_readme", json!({})).await;
    assert_eq!(structured(&readme)["spaceReadme"]["body"], "Owner body\n");
    let collection = call(
        "read_collection_readme",
        json!({ "collectionPath": "tasks" }),
    )
    .await;
    assert_eq!(structured(&collection)["collectionPath"], "tasks");
    assert_eq!(
        structured(&collection)["collectionReadme"]["meta"]["created"],
        "indexed-created"
    );
    let item = call("read_collection_item", json!({ "path": "tasks/item.md" })).await;
    let item = &structured(&item)["item"];
    // Malformed frontmatter is preserved as source, with a warning.
    assert_eq!(item["body"], SOURCES[4].1);
    assert!(!item["warnings"].as_array().unwrap().is_empty());

    for (name, args, code) in [
        (
            "read_page",
            json!({ "path": "tasks/item.md" }),
            "NOT_A_STANDALONE_PAGE",
        ),
        (
            "read_page",
            json!({ "path": "README.md" }),
            "NOT_A_STANDALONE_PAGE",
        ),
        (
            "read_collection_item",
            json!({ "path": "leaf.md" }),
            "NOT_A_COLLECTION_ITEM",
        ),
        (
            "read_collection_readme",
            json!({ "collectionPath": "folder" }),
            "CONTENT_OWNER_MISMATCH",
        ),
        (
            "read_page",
            json!({ "path": "absent.md" }),
            "FILE_NOT_FOUND",
        ),
        (
            "read_page",
            json!({ "spaceId": "missing", "path": "a.md" }),
            "SPACE_NOT_FOUND",
        ),
        ("read_page", json!({ "path": 7 }), "SERIALIZATION_ERROR"),
    ] {
        assert_eq!(error_code(&call(name, args).await), code, "{name}");
    }

    let child = call(
        "read_page",
        json!({ "spaceId": "child", "path": "note.md" }),
    )
    .await;
    assert_eq!(structured(&child)["page"]["body"], "Child note\n");
    let keys = host.pool_keys.lock().unwrap().clone();
    assert!(keys.contains(&IndexKey::Root(fixture.project.clone())));
    assert!(keys.contains(&IndexKey::Space {
        project: fixture.project.clone(),
        space_id: "child".to_string()
    }));

    for (path, source) in SOURCES {
        assert_eq!(
            fs::read_to_string(fixture.project.join(path)).unwrap(),
            source
        );
    }
    assert!(!fixture.project.join(".svode/index.db").exists());
    assert!(!fixture.project.join(".git").exists());
}

#[tokio::test]
async fn navigation_lists_tree_and_collections_of_the_selected_space() {
    let fixture = fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);

    let pages = call_tool(&host, Some(&target), "list_pages", json!({})).await;
    let pages = structured(&pages);
    let paths = pages["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["folder/README.md", "leaf.md", "tasks/README.md"]);
    assert_eq!(pages["limit"], 50);

    let folder = call_tool(
        &host,
        Some(&target),
        "list_pages",
        json!({ "path": "folder", "limit": 500 }),
    )
    .await;
    assert_eq!(structured(&folder)["limit"], 200);
    assert!(
        structured(&folder)["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|node| node["path"].as_str().unwrap().starts_with("folder"))
    );

    let collections = call_tool(&host, Some(&target), "list_collections", json!({})).await;
    let collections = structured(&collections)["collections"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(collections.len(), 1);
    let child = call_tool(
        &host,
        Some(&target),
        "list_collections",
        json!({ "spaceId": "child" }),
    )
    .await;
    assert!(
        structured(&child)["collections"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn public_path_policy_rejects_escapes_before_reading() {
    let fixture = fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let mut cases = vec![
        ("/etc/passwd.md", "INVALID_PATH"),
        ("C:/tmp/a.md", "INVALID_PATH"),
        ("folder/../leaf.md", "INVALID_PATH"),
        (".git/config.md", "PATH_FORBIDDEN"),
        (".svode/notes.md", "PATH_FORBIDDEN"),
        ("leaf.txt", "INVALID_PATH"),
    ];
    if cfg!(unix) {
        cases.push(("link/secret.md", "PATH_FORBIDDEN"));
    }
    for (path, code) in cases {
        let result = call_tool(&host, Some(&target), "read_page", json!({ "path": path })).await;
        assert_eq!(error_code(&result), code, "{path}");
    }
    let listing = call_tool(
        &host,
        Some(&target),
        "list_pages",
        json!({ "path": "../outside" }),
    )
    .await;
    assert_eq!(error_code(&listing), "INVALID_PATH");
}

#[tokio::test]
async fn requests_without_project_and_tools_outside_the_host_catalog() {
    let fixture = fixture();
    let host = FixtureHost::new(None);

    for name in ["get_project_info", "list_spaces", "read_space_readme"] {
        assert_eq!(
            error_code(&call_tool(&host, None, name, json!({})).await),
            "NO_ACTIVE_PROJECT"
        );
    }
    let guide = call_tool(&host, None, "get_svode_guide", json!({})).await;
    assert!(
        structured(&guide)["guide"]
            .as_str()
            .unwrap()
            .contains("Svode MCP guide")
    );
    let manifest = call_tool(
        &host,
        None,
        "validate_app_manifest",
        json!({ "yaml": "runtime:\n  type: url\n  url: https://example.com\n" }),
    )
    .await;
    assert_eq!(structured(&manifest)["valid"], true);

    assert_eq!(
        error_code(&call_tool(&host, None, "list_routines", json!({ "spaceId": "root" })).await),
        "NO_ACTIVE_PROJECT"
    );

    let target = root_target(&fixture);
    let unknown = call_tool(&host, Some(&target), "legacy_tool", json!({})).await;
    assert_eq!(error_code(&unknown), "UNKNOWN_TOOL");

    let limited = FixtureHost::serving(&FIRST_SLICE_TOOLS);
    let excluded = call_tool(&limited, Some(&target), "write_page", json!({})).await;
    assert_eq!(error_code(&excluded), "UNKNOWN_TOOL");
}

/// Writable fixture: one local repository with a standalone Page, a link
/// source, a schema-backed Collection and a child Space.
fn write_fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project").canonicalize_or_create();
    fs::create_dir_all(project.join(".git")).unwrap();
    write(
        &project.join(".svode/config.json"),
        &json!({ "name": "Project", "spaces": [{ "id": "child", "path": "child", "repo": null }] })
            .to_string(),
    );
    write(
        &project.join("child/.svode/config.json"),
        &json!({ "name": "Child" }).to_string(),
    );
    write(
        &project.join("tasks/schema.yaml"),
        "columns:\n  - { name: Status, type: text, default: Todo }\n  - { name: Points, type: number }\nviews: []\n",
    );
    for (path, source) in [
        ("README.md", "---\ntitle: Project\n---\nOwner body\n"),
        (
            "leaf.md",
            "---\ntitle: Leaf\nicon: L\ndescription: Kept\n---\nLeaf body\n",
        ),
        ("links.md", "---\ntitle: Links\n---\n[Leaf](leaf.md)\n"),
        (
            "tasks/README.md",
            "---\ntitle: Tasks\n---\nCollection body\n",
        ),
        (
            "tasks/a.md",
            "---\ntitle: A\nStatus: Todo\n---\nItem body\n",
        ),
        ("child/README.md", "---\ntitle: Child\n---\nChild owner\n"),
    ] {
        write(&project.join(path), source);
    }
    Fixture {
        _temp: temp,
        project,
    }
}

fn read(fixture: &Fixture, path: &str) -> String {
    fs::read_to_string(fixture.project.join(path)).unwrap()
}

/// Current `sourceVersion` of a source of the fixture project.
fn version(space: &Path, path: &str) -> String {
    svode_core::page::current_source_version(space, path)
        .unwrap()
        .as_str()
        .to_string()
}

fn changed(value: &Value) -> Vec<String> {
    let mut paths = value["changedPaths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|path| path.as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

#[tokio::test]
async fn body_writes_project_actual_paths_through_the_shared_operation() {
    let fixture = write_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);

    let root = fixture.project.as_path();
    // Missing and null title are body-only; the path never changes.
    for mut args in [
        json!({ "path": "leaf.md", "content": "First body\n" }),
        json!({ "path": "leaf.md", "content": "Second body\n", "title": null }),
    ] {
        args["sourceVersion"] = json!(version(root, "leaf.md"));
        let result = call("write_page", args).await;
        let result = structured(&result);
        assert_eq!(result["path"], "leaf.md");
        assert_eq!(result["newPath"], Value::Null);
        assert_eq!(changed(result), ["leaf.md"]);
    }
    assert!(read(&fixture, "leaf.md").ends_with("Second body\n"));
    assert!(
        host.nonces
            .take_metadata(&fixture.project.join("leaf.md"))
            .is_some(),
        "watcher echo nonce is published into the host registry"
    );

    let noop = call(
        "write_page",
        json!({ "path": "leaf.md", "content": "Second body\n", "sourceVersion": version(root, "leaf.md") }),
    )
    .await;
    assert!(changed(structured(&noop)).is_empty());
    assert_eq!(structured(&noop)["sourceVersion"], version(root, "leaf.md"));

    // A title intent renames through Desktop naming and rewrites links.
    let renamed = call(
        "write_page",
        json!({ "path": "leaf.md", "content": "Renamed body\n", "title": "Renamed", "sourceVersion": version(root, "leaf.md") }),
    )
    .await;
    let renamed = structured(&renamed);
    assert_eq!(renamed["sourceVersion"], version(root, "Renamed.md"));
    assert_eq!(renamed["path"], "Renamed.md");
    assert_eq!(renamed["newPath"], "Renamed.md");
    assert_eq!(changed(renamed), ["Renamed.md", "leaf.md", "links.md"]);
    assert!(!fixture.project.join("leaf.md").exists());
    assert!(read(&fixture, "links.md").contains("(Renamed.md)"));

    // Root README keeps its path; a nested Collection README renames its
    // directory and reports the resulting owner.
    let space = call(
        "write_space_readme",
        json!({ "content": "New owner body\n", "title": "Renamed Project", "sourceVersion": version(root, "README.md") }),
    )
    .await;
    assert_eq!(structured(&space)["path"], "README.md");
    assert_eq!(structured(&space)["newPath"], Value::Null);
    assert!(read(&fixture, "README.md").contains("title: Renamed Project"));

    let collection = call(
        "write_collection_readme",
        json!({ "collectionPath": "tasks", "content": "Board\n", "title": "Backlog", "sourceVersion": version(root, "tasks/README.md") }),
    )
    .await;
    let collection = structured(&collection);
    assert_eq!(collection["path"], "Backlog/README.md");
    assert_eq!(collection["collectionPath"], "Backlog");
    assert!(fixture.project.join("Backlog/a.md").exists());

    let body = call(
        "update_collection_item_body",
        json!({ "path": "Backlog/a.md", "body": "Item update\n", "sourceVersion": version(root, "Backlog/a.md") }),
    )
    .await;
    assert_eq!(structured(&body)["path"], "Backlog/a.md");
    assert!(read(&fixture, "Backlog/a.md").contains("Status: Todo"));
    assert!(read(&fixture, "Backlog/a.md").ends_with("Item update\n"));

    let child = call(
        "write_space_readme",
        json!({ "spaceId": "child", "content": "Child update\n", "sourceVersion": version(&root.join("child"), "README.md") }),
    )
    .await;
    assert_eq!(changed(structured(&child)), ["README.md"]);
    assert!(read(&fixture, "child/README.md").ends_with("Child update\n"));

    for (name, args, code) in [
        (
            "write_page",
            json!({ "path": "Backlog/a.md", "content": "x", "sourceVersion": "v" }),
            "NOT_A_STANDALONE_PAGE",
        ),
        (
            "update_collection_item_body",
            json!({ "path": "Renamed.md", "body": "x", "sourceVersion": "v" }),
            "NOT_A_COLLECTION_ITEM",
        ),
        (
            "write_page",
            json!({ "path": ".svode/x.md", "content": "x", "sourceVersion": "v" }),
            "PATH_FORBIDDEN",
        ),
        (
            "write_page",
            json!({ "path": "Renamed.md" }),
            "SERIALIZATION_ERROR",
        ),
    ] {
        assert_eq!(error_code(&call(name, args).await), code, "{name}");
    }
    // Every body write requires the version of the source it replaces; the
    // decode fails before any effect.
    let before = read(&fixture, "Renamed.md");
    for (name, args) in [
        (
            "write_page",
            json!({ "path": "Renamed.md", "content": "x" }),
        ),
        ("write_space_readme", json!({ "content": "x" })),
        (
            "write_collection_readme",
            json!({ "collectionPath": "Backlog", "content": "x" }),
        ),
        (
            "update_collection_item_body",
            json!({ "path": "Backlog/a.md", "body": "x" }),
        ),
    ] {
        let result = call(name, args).await;
        assert_eq!(error_code(&result), "SERIALIZATION_ERROR", "{name}");
        assert!(result.content[0].text.contains("sourceVersion"), "{name}");
    }
    assert_eq!(read(&fixture, "Renamed.md"), before);

    // A version of other bytes is stale: nothing is written and no fresh
    // version is handed out, so the caller has to read again.
    let stale = call(
        "write_page",
        json!({ "path": "Renamed.md", "content": "Stale\n", "sourceVersion": "outdated" }),
    )
    .await;
    assert_eq!(error_code(&stale), "SOURCE_STALE");
    let error = &stale.structured_content.as_ref().unwrap()["error"];
    assert_eq!(error["path"], "Renamed.md");
    assert!(error.get("sourceVersion").is_none());
    assert_eq!(read(&fixture, "Renamed.md"), before);
}

#[tokio::test]
async fn metadata_patches_keep_missing_clear_null_and_read_on_empty_patch() {
    let fixture = write_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);

    let before = read(&fixture, "leaf.md");
    let empty = call("update_page_metadata", json!({ "path": "leaf.md" })).await;
    assert!(changed(structured(&empty)).is_empty());
    assert_eq!(structured(&empty)["page"]["meta"]["icon"], "L");
    assert_eq!(read(&fixture, "leaf.md"), before);

    let cleared = call(
        "update_page_metadata",
        json!({ "path": "leaf.md", "description": null, "icon": "N" }),
    )
    .await;
    let cleared = structured(&cleared);
    assert_eq!(cleared["page"]["meta"]["icon"], "N");
    assert!(
        cleared["page"]["meta"]
            .get("description")
            .is_none_or(Value::is_null)
    );
    assert!(!read(&fixture, "leaf.md").contains("description"));
    assert!(read(&fixture, "leaf.md").ends_with("Leaf body\n"));

    let item = call(
        "update_collection_item_metadata",
        json!({ "path": "tasks/a.md", "title": "Item B" }),
    )
    .await;
    assert_eq!(structured(&item)["item"]["path"], "tasks/Item B.md");
    assert!(read(&fixture, "tasks/Item B.md").contains("Status: Todo"));

    let collection = call(
        "update_collection_metadata",
        json!({ "collectionPath": "tasks", "title": "Board" }),
    )
    .await;
    let collection = structured(&collection);
    assert_eq!(collection["collectionPath"], "Board");
    assert_eq!(collection["collectionReadme"]["path"], "Board/README.md");

    let space = call(
        "update_space_metadata",
        json!({ "title": "Renamed Project", "icon": "R" }),
    )
    .await;
    assert_eq!(structured(&space)["spaceReadme"]["path"], "README.md");
    assert_eq!(structured(&space)["spaceReadme"]["meta"]["icon"], "R");

    assert_eq!(
        error_code(
            &call(
                "update_collection_item_metadata",
                json!({ "path": "leaf.md", "icon": "x" })
            )
            .await
        ),
        "NOT_A_COLLECTION_ITEM"
    );
}

#[tokio::test]
async fn create_page_uses_the_shared_create_and_rejects_legacy_arguments() {
    let fixture = write_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);

    let page = call(
        "create_page",
        json!({ "parentPath": "", "title": "Fresh", "content": "Hello\n", "icon": "F" }),
    )
    .await;
    let page = structured(&page);
    assert_eq!(page["path"], "Fresh.md");
    assert_eq!(page["page"]["meta"]["icon"], "F");
    assert!(changed(page).contains(&"Fresh.md".to_string()));
    assert!(read(&fixture, "Fresh.md").ends_with("Hello\n"));

    let item = call(
        "create_page",
        json!({ "parentPath": "tasks", "title": "Scheduled", "properties": { "Points": 3 } }),
    )
    .await;
    let item = structured(&item);
    assert_eq!(item["path"], "tasks/Scheduled.md");
    let source = read(&fixture, "tasks/Scheduled.md");
    assert!(source.contains("Status: Todo"), "{source}");
    assert!(source.contains("Points: 3"), "{source}");

    let conflict = call("create_page", json!({ "parentPath": "", "title": "Fresh" })).await;
    assert_eq!(error_code(&conflict), "PAGE_NAME_CONFLICT");
    let evidence = &conflict.structured_content.as_ref().unwrap()["error"];
    assert_eq!(evidence["conflicts"][0]["path"], "Fresh.md");

    for (args, code) in [
        (
            json!({ "parentPath": "", "title": "Legacy", "path": "Legacy.md" }),
            "SERIALIZATION_ERROR",
        ),
        (
            json!({ "parentPath": "tasks", "title": "Legacy", "fields": { "Status": "x" } }),
            "SERIALIZATION_ERROR",
        ),
        (json!({ "path": "Legacy.md" }), "SERIALIZATION_ERROR"),
        (
            json!({ "parentPath": "", "title": "Legacy", "properties": { "title": "x" } }),
            "SVODE_ERROR",
        ),
    ] {
        assert_eq!(
            error_code(&call("create_page", args.clone()).await),
            code,
            "{args}"
        );
    }
    assert!(!fixture.project.join("Legacy.md").exists());
    assert!(!fixture.project.join("tasks/Legacy.md").exists());
}

#[tokio::test]
async fn create_collection_template_populates_all_shapes_excluded_from_item_queries() {
    use svode_core::page::{store, templates};

    let fixture = write_fixture();
    let schema = "templates: { default: seed, order: [seed] }\ncolumns:\n  - { name: Status, type: text, default: Todo }\n  - { name: Active, type: boolean, default: true }\n  - { name: Tags, type: multi_select, options: [ready], default: [ready] }\n  - { name: Owner, type: relation, relation: people, limit: one }\n  - { name: Key, type: unique_id, prefix: TASK, next: 5 }\nviews: []\n";
    write(&fixture.project.join("tasks/schema.yaml"), schema);
    write(
        &fixture.project.join("tasks/.templates/seed.md"),
        "---\ntitle: Seed\n---\n",
    );
    write(
        &fixture.project.join("people/schema.yaml"),
        "columns: []\nviews: []\n",
    );
    write(
        &fixture.project.join("people/Ada.md"),
        "---\ntitle: Ada\n---\n",
    );
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let space = target.project_path.as_str();
    let body = "# Reproduce\n\n- First step\n- Second step\n";
    let cover = json!({ "type": "color", "value": "blue" });
    for (kind, expected_slug, expected_path) in [
        ("leaf", "bug", "tasks/.templates/bug.md"),
        ("folder", "bug-1", "tasks/.templates/bug-1/README.md"),
        (
            "nested_collection",
            "bug-2",
            "tasks/.templates/bug-2/README.md",
        ),
    ] {
        let result = call_tool(
            &host,
            Some(&target),
            "create_collection_template",
            json!({
                "collectionPath": "tasks", "title": "Bug", "kind": kind, "content": body,
                "icon": "🐛", "description": "Triage new bugs", "cover": cover,
                "properties": { "Status": "Waiting", "Active": false, "Tags": [], "Owner": "Ada.md" },
            }),
        )
        .await;
        let result = structured(&result);
        assert_eq!(result["slug"], expected_slug);
        assert_eq!(result["path"], expected_path);
        assert!(changed(result).contains(&expected_path.to_string()));
        let page = store::read(space, expected_path).unwrap();
        assert_eq!(page.body, body);
        let meta = serde_json::to_value(page.meta).unwrap();
        assert_eq!(meta["title"], "Bug");
        assert_eq!(meta["icon"], "🐛");
        assert_eq!(meta["description"], "Triage new bugs");
        assert_eq!(meta["cover"], cover);
        assert_eq!(meta["extra"]["Status"], "Waiting");
        assert_eq!(meta["extra"]["Active"], false);
        assert_eq!(meta["extra"]["Tags"], json!([]));
        assert_eq!(meta["extra"]["Owner"], "Ada.md");
        assert!(meta["extra"].get("Key").is_none());
        let template_dir = fixture.project.join("tasks/.templates").join(expected_slug);
        assert_eq!(
            template_dir.join("schema.yaml").is_file(),
            kind == "nested_collection"
        );
    }

    let minimal = call_tool(
        &host,
        Some(&target),
        "create_collection_template",
        json!({ "collectionPath": "tasks", "title": "Minimal", "kind": "leaf" }),
    )
    .await;
    let minimal = store::read(space, structured(&minimal)["path"].as_str().unwrap()).unwrap();
    assert_eq!(minimal.body, "");
    assert_eq!(minimal.meta.extra["Status"].as_str(), Some("Todo"));
    assert_eq!(minimal.meta.extra["Active"].as_bool(), Some(true));
    assert_eq!(read(&fixture, "tasks/schema.yaml"), schema);

    let inventory = templates::list(space, "tasks").unwrap();
    assert_eq!(inventory[0].slug, "seed");
    assert!(inventory[0].is_default);
    assert_eq!(inventory.len(), 5);
    let collections = call_tool(&host, Some(&target), "list_collections", json!({})).await;
    let tasks = structured(&collections)["collections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|collection| collection["path"] == "tasks")
        .unwrap();
    assert_eq!(tasks["rowCount"], 1);
    let host = indexed_host(&fixture, host).await;
    let rows = call_tool(
        &host,
        Some(&target),
        "query_collection_items",
        json!({ "collectionPath": "tasks" }),
    )
    .await;
    assert_eq!(titles(&structured(&rows)["items"]), ["A"]);

    let item = templates::instantiate(
        space,
        "tasks",
        "bug-2",
        "tasks",
        Some("From preset".into()),
        false,
        false,
        None,
    )
    .unwrap()
    .page;
    assert_eq!(item.body, body);
    let meta = serde_json::to_value(item.meta).unwrap();
    assert_eq!(meta["extra"]["Key"], 5);
    assert_eq!(meta["extra"]["Status"], "Waiting");
    assert_eq!(meta["extra"]["Active"], false);
    assert_eq!(meta["extra"]["Tags"], json!([]));
    assert_eq!(meta["extra"]["Owner"], "Ada.md");
    assert_eq!(meta["cover"], cover);
}

#[tokio::test]
async fn create_collection_template_rejects_invalid_values_and_access_before_writing() {
    let fixture = write_fixture();
    write(
        &fixture.project.join("tasks/schema.yaml"),
        "columns:\n  - { name: Key, type: unique_id, next: 3 }\n  - { name: Points, type: number }\nviews: []\n",
    );
    write(
        &fixture.project.join("child/tasks/schema.yaml"),
        "columns: []\nviews: []\n",
    );
    let host = FixtureHost::new(None);
    let denied = FixtureHost::denying_mutations();
    let target = root_target(&fixture);
    let before = source_snapshot(&fixture.project);
    for (host, path, properties, expected) in [
        (&host, "tasks", json!({"Points": "wrong"}), "SVODE_ERROR"),
        (&host, "tasks", json!({"Key": null}), "SVODE_ERROR"),
        (&host, "child/tasks", json!({}), "PATH_IN_OTHER_SPACE"),
        (&denied, "tasks", json!({}), "REPOSITORY_ACCESS_DENIED"),
    ] {
        let result = call_tool(
            host,
            Some(&target),
            "create_collection_template",
            json!({
                "collectionPath": path, "title": "Refused", "kind": "nested_collection", "properties": properties,
            }),
        )
        .await;
        assert_eq!(error_code(&result), expected, "{result:?}");
        assert_eq!(source_snapshot(&fixture.project), before);
        assert!(!fixture.project.join("tasks/.templates").exists());
        assert!(!fixture.project.join("child/tasks/.templates").exists());
    }
}

#[tokio::test]
async fn create_page_under_a_leaf_rewrites_and_reports_the_links_of_another_space() {
    let fixture = write_fixture();
    write(
        &fixture.project.join("child/Cross.md"),
        "---\ntitle: Cross\n---\n[Leaf](../leaf.md)\n",
    );
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);

    let page = call_tool(
        &host,
        Some(&target),
        "create_page",
        json!({ "parentPath": "leaf.md", "title": "Inner" }),
    )
    .await;
    let page = structured(&page);

    assert_eq!(page["path"], "leaf/Inner.md");
    assert!(!fixture.project.join("leaf.md").exists());
    assert_eq!(
        read(&fixture, "child/Cross.md"),
        "---\ntitle: Cross\n---\n[Leaf](../leaf/README.md)\n"
    );
    assert_eq!(
        read(&fixture, "links.md"),
        "---\ntitle: Links\n---\n[Leaf](leaf/README.md)\n"
    );
    let changed = changed(page);
    for path in [
        "child/Cross.md",
        "links.md",
        "leaf.md",
        "leaf/README.md",
        "leaf/Inner.md",
    ] {
        assert!(changed.contains(&path.to_string()), "{path}: {changed:?}");
    }
}

#[tokio::test]
async fn item_field_batch_is_one_action_with_the_shared_rename() {
    let fixture = write_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);

    let empty = call(
        "update_collection_item_fields",
        json!({ "path": "tasks/a.md", "fields": {} }),
    )
    .await;
    assert!(changed(structured(&empty)).is_empty());

    let before = read(&fixture, "tasks/a.md");
    let invalid = call(
        "update_collection_item_fields",
        json!({ "path": "tasks/a.md", "fields": { "Status": "Done", "Points": "many" } }),
    )
    .await;
    assert!(invalid.is_error);
    assert_eq!(read(&fixture, "tasks/a.md"), before);

    let updated = call(
        "update_collection_item_fields",
        json!({ "path": "tasks/a.md", "fields": { "Points": 5, "Status": "Done", "title": "Shipped" } }),
    )
    .await;
    let updated = structured(&updated);
    assert_eq!(updated["item"]["path"], "tasks/Shipped.md");
    assert_eq!(changed(updated), ["tasks/Shipped.md", "tasks/a.md"]);
    let source = read(&fixture, "tasks/Shipped.md");
    assert!(source.contains("Status: Done") && source.contains("Points: 5"));
}

#[tokio::test]
async fn mutations_authorize_every_repository_before_the_first_write() {
    let fixture = write_fixture();
    let denied = FixtureHost::denying_mutations();
    let target = root_target(&fixture);
    let sources = [
        "README.md",
        "leaf.md",
        "links.md",
        "tasks/a.md",
        "child/README.md",
    ]
    .map(|path| read(&fixture, path));
    for (name, args) in [
        (
            "write_page",
            json!({ "path": "leaf.md", "content": "x", "title": "Moved", "sourceVersion": "v" }),
        ),
        ("create_page", json!({ "parentPath": "", "title": "New" })),
        (
            "update_page_metadata",
            json!({ "path": "leaf.md", "icon": "x" }),
        ),
        (
            "write_space_readme",
            json!({ "content": "x", "sourceVersion": "v" }),
        ),
        ("update_space_metadata", json!({ "icon": "x" })),
        (
            "write_collection_readme",
            json!({ "collectionPath": "tasks", "content": "x", "sourceVersion": "v" }),
        ),
        (
            "update_collection_metadata",
            json!({ "collectionPath": "tasks", "icon": "x" }),
        ),
        (
            "update_collection_item_fields",
            json!({ "path": "tasks/a.md", "fields": { "Status": "x" } }),
        ),
        (
            "update_collection_item_body",
            json!({ "path": "tasks/a.md", "body": "x", "sourceVersion": "v" }),
        ),
        (
            "update_collection_item_metadata",
            json!({ "path": "tasks/a.md", "icon": "x" }),
        ),
        (
            "write_space_readme",
            json!({ "spaceId": "child", "content": "x", "sourceVersion": "v" }),
        ),
    ] {
        let result = call_tool(&denied, Some(&target), name, args).await;
        assert_eq!(error_code(&result), "REPOSITORY_ACCESS_DENIED", "{name}");
    }
    for (path, source) in [
        "README.md",
        "leaf.md",
        "links.md",
        "tasks/a.md",
        "child/README.md",
    ]
    .iter()
    .zip(&sources)
    {
        assert_eq!(&read(&fixture, path), source, "{path}");
    }
    assert!(!fixture.project.join("New.md").exists());
    assert!(
        denied
            .authorized()
            .iter()
            .all(|repository| repository == &fixture.project)
    );
}

#[tokio::test]
async fn a_title_whose_rename_repositories_refuse_keeps_the_filename_with_a_warning() {
    let fixture = write_fixture();
    let project = &fixture.project;
    write(
        &project.join(".svode/config.json"),
        &json!({ "name": "Project", "spaces": [
            { "id": "child", "path": "child", "repo": null },
            { "id": "other", "path": "other", "repo": null }
        ] })
        .to_string(),
    );
    write(
        &project.join("other/.svode/config.json"),
        &json!({ "name": "Other" }).to_string(),
    );
    write(&project.join("other/README.md"), "---\ntitle: Other\n---\n");
    for space in ["child", "other"] {
        fs::create_dir_all(project.join(space).join(".git")).unwrap();
        write(
            &project.join(space).join("links.md"),
            "[Leaf](../leaf.md)\n",
        );
    }
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    host.index
        .upsert_space(project, "other", "other", SpaceStatus::Ready, None)
        .await;
    let denied = [project.join("child"), project.join("other")];
    *host.denied_repositories.lock().unwrap() = denied.to_vec();
    let target = root_target(&fixture);
    let links = ["child/links.md", "other/links.md"].map(|path| read(&fixture, path));

    let result = call_tool(
        &host,
        Some(&target),
        "update_page_metadata",
        json!({ "path": "leaf.md", "title": "Moved" }),
    )
    .await;

    assert!(!result.is_error, "{:?}", result.structured_content);
    let value = structured(&result);
    assert_eq!(value["page"]["path"], "leaf.md");
    assert_eq!(value["page"]["meta"]["title"], "Moved");
    let warning = &value["warnings"][0];
    assert_eq!(warning["kind"], "filename_rename_deferred");
    assert_eq!(warning["reason"], "repository_access_denied");
    let mut named = warning["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|blocker| PathBuf::from(blocker["repositoryPath"].as_str().unwrap()))
        .collect::<Vec<_>>();
    named.sort();
    assert_eq!(named, denied.to_vec());
    assert!(!project.join("Moved.md").exists());
    for (path, source) in ["child/links.md", "other/links.md"].iter().zip(&links) {
        assert_eq!(&read(&fixture, path), source, "{path}");
    }

    // A refusal of the Page repository writes nothing; the aggregated
    // refusal keeps the public error of its first repository.
    host.denied_repositories
        .lock()
        .unwrap()
        .push(project.clone());
    let refused = call_tool(
        &host,
        Some(&target),
        "update_page_metadata",
        json!({ "path": "leaf.md", "title": "Refused" }),
    )
    .await;
    assert_eq!(error_code(&refused), "REPOSITORY_ACCESS_DENIED");
    let error = &refused.structured_content.as_ref().unwrap()["error"];
    assert_eq!(error["repositoryId"], format!("id-{}", project.display()));
    assert!(error.get("blockers").is_none());
    assert!(read(&fixture, "leaf.md").contains("title: Moved"));

    host.denied_repositories.lock().unwrap().clear();
    let renamed = call_tool(
        &host,
        Some(&target),
        "update_page_metadata",
        json!({ "path": "leaf.md", "title": "Moved" }),
    )
    .await;
    assert!(!renamed.is_error, "{:?}", renamed.structured_content);
    assert_eq!(structured(&renamed)["page"]["path"], "Moved.md");
    assert!(read(&fixture, "child/links.md").contains("Moved.md"));
}

#[tokio::test]
async fn filename_collision_is_an_applied_write_with_a_warning() {
    let fixture = write_fixture();
    write(
        &fixture.project.join("Taken.md"),
        "---\ntitle: Other\n---\nOccupied\n",
    );
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);

    let result = call_tool(
        &host,
        Some(&target),
        "write_page",
        json!({ "path": "leaf.md", "content": "Body\n", "title": "Taken", "sourceVersion": version(&fixture.project, "leaf.md") }),
    )
    .await;
    let result = structured(&result);
    // The display name is saved; the occupied filename keeps the prior path
    // without a fictitious rename.
    assert_eq!(result["path"], "leaf.md");
    assert_eq!(result["newPath"], Value::Null);
    assert_eq!(result["warnings"][0]["kind"], "filename_rename_collision");
    assert_eq!(
        read(&fixture, "Taken.md"),
        "---\ntitle: Other\n---\nOccupied\n"
    );
    let source = read(&fixture, "leaf.md");
    assert!(source.contains("title: Taken") && source.ends_with("Body\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn handled_source_failure_rolls_back_the_whole_request() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = write_fixture();
    let links = fixture.project.join("links.md");
    fs::set_permissions(&links, fs::Permissions::from_mode(0o444)).unwrap();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let before = read(&fixture, "leaf.md");

    let result = call_tool(
        &host,
        Some(&target),
        "write_page",
        json!({ "path": "leaf.md", "content": "Lost body\n", "title": "Moved", "sourceVersion": version(&fixture.project, "leaf.md") }),
    )
    .await;
    fs::set_permissions(&links, fs::Permissions::from_mode(0o644)).unwrap();

    // The rejected write is a business failure with the source cause, not an
    // applied result or a recovery failure.
    assert_eq!(error_code(&result), "SVODE_ERROR");
    assert!(
        result.content[0].text.contains("ermission denied"),
        "{:?}",
        result.content
    );
    assert_eq!(read(&fixture, "leaf.md"), before);
    assert!(!fixture.project.join("Moved.md").exists());
    assert_eq!(
        read(&fixture, "links.md"),
        "---\ntitle: Links\n---\n[Leaf](leaf.md)\n"
    );
}

/// Indexed fixture in one Git repository: root Space with a linked Page,
/// a schema-backed Collection and a relation target Collection, and a
/// registered child Space with its own index pool.
fn index_fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project").canonicalize_or_create();
    write(
        &project.join(".svode/config.json"),
        &json!({
            "name": "Project",
            "spaces": [{ "id": "child", "path": "child", "repo": null }]
        })
        .to_string(),
    );
    write(
        &project.join("child/.svode/config.json"),
        &json!({ "name": "Child" }).to_string(),
    );
    write(&project.join("README.md"), "---\ntitle: Project\n---\n");
    write(
        &project.join("notes.md"),
        "---\ntitle: Root Needle\n---\nNeedle root body [Alpha](tasks/alpha.md)\n",
    );
    write(
        &project.join("tasks/schema.yaml"),
        "columns:\n  - name: Status\n    type: text\n  - name: Points\n    type: number\nviews:\n  - type: table\n    name: Table\n",
    );
    write(&project.join("tasks/README.md"), "---\ntitle: Tasks\n---\n");
    write(
        &project.join("tasks/alpha.md"),
        "---\ntitle: Alpha\nStatus: Todo\nPoints: 3\n---\nAlpha body\n",
    );
    write(
        &project.join("tasks/beta.md"),
        "---\ntitle: Beta\nStatus: Done\nPoints: 1\n---\nBeta body\n",
    );
    write(
        &project.join("sprints/schema.yaml"),
        "columns: []\nviews: []\n",
    );
    write(
        &project.join("sprints/README.md"),
        "---\ntitle: Sprints\n---\n",
    );
    write(&project.join("sprints/one.md"), "---\ntitle: One\n---\n");
    write(&project.join("child/README.md"), "---\ntitle: Child\n---\n");
    write(
        &project.join("child/brief.md"),
        "---\ntitle: Child Needle\n---\nNeedle child body\n",
    );
    git(&project, &["init", "-q"]);
    git(&project, &["config", "user.email", "agent@example.com"]);
    git(&project, &["config", "user.name", "Agent"]);
    git(&project, &["config", "maintenance.auto", "false"]);
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "fixture"]);
    Fixture {
        _temp: temp,
        project,
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// Host whose index state holds reindexed root and child pools, as the
/// Desktop host keeps them for an open project.
async fn indexed_host(fixture: &Fixture, host: FixtureHost) -> FixtureHost {
    let project = &fixture.project;
    host.index
        .upsert_space(
            project,
            "child",
            "child",
            SpaceStatus::Ready,
            Some("Child".to_string()),
        )
        .await;
    let root = host
        .index
        .get_or_create(&IndexKey::Root(project.clone()))
        .await
        .unwrap();
    full_reindex::<GitCli>(None, &root, project, &["child".to_string()])
        .await
        .unwrap();
    let child = host
        .index
        .get_or_create(&IndexKey::Space {
            project: project.clone(),
            space_id: "child".to_string(),
        })
        .await
        .unwrap();
    full_reindex::<GitCli>(None, &child, &project.join("child"), &[])
        .await
        .unwrap();
    host
}

fn titles(items: &Value) -> Vec<String> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            item["title"]
                .as_str()
                .or_else(|| item["meta"]["title"].as_str())
                .unwrap()
                .to_string()
        })
        .collect()
}

const INDEX_BACKED_TOOLS: [&str; 17] = [
    "get_collection_schema",
    "query_collection_items",
    "list_actors",
    "search_pages",
    "search_knowledge",
    "get_knowledge_node",
    "get_knowledge_neighbors",
    "get_related_context",
    "get_knowledge_status",
    "get_git_status",
    "add_collection_column",
    "update_collection_column",
    "delete_collection_column",
    "add_collection_view",
    "update_collection_view",
    "delete_collection_view",
    "validate_collection_integrity",
];

#[tokio::test]
async fn collection_schema_and_query_read_the_host_index() {
    let fixture = index_fixture();
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);

    let schema = call_tool(
        &host,
        Some(&target),
        "get_collection_schema",
        json!({ "collectionPath": "tasks" }),
    )
    .await;
    let columns = structured(&schema)["schema"]["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| column["name"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(columns, vec!["Status", "Points"]);

    let sorted = call_tool(
        &host,
        Some(&target),
        "query_collection_items",
        json!({
            "collectionPath": "tasks",
            "sort": [{ "field": "Points", "desc": false }],
            "limit": 500,
            "offset": -3
        }),
    )
    .await;
    let sorted = structured(&sorted);
    assert_eq!(titles(&sorted["items"]), vec!["Beta", "Alpha"]);
    assert_eq!(sorted["limit"], 200);
    assert_eq!(sorted["offset"], 0);
    assert!(sorted["items"][0]["meta"]["created"].is_string());

    let filtered = call_tool(
        &host,
        Some(&target),
        "query_collection_items",
        json!({
            "collectionPath": "tasks",
            "filter": [{ "field": "Status", "op": "eq", "value": "Done" }],
            "limit": 1
        }),
    )
    .await;
    assert_eq!(titles(&structured(&filtered)["items"]), vec!["Beta"]);

    let unknown_field = call_tool(
        &host,
        Some(&target),
        "query_collection_items",
        json!({
            "collectionPath": "tasks",
            "filter": [{ "field": "Missing", "op": "eq", "value": "x" }]
        }),
    )
    .await;
    assert!(unknown_field.is_error);

    let escaped = call_tool(
        &host,
        Some(&target),
        "query_collection_items",
        json!({ "collectionPath": "../outside" }),
    )
    .await;
    assert!(escaped.is_error);
}

#[tokio::test]
async fn query_filters_follow_the_unified_semantics() {
    let fixture = index_fixture();
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);
    let query = |filter: Value| {
        call_tool(
            &host,
            Some(&target),
            "query_collection_items",
            json!({ "collectionPath": "tasks", "filter": filter }),
        )
    };

    // Free text ignores case.
    let filtered = query(json!([{ "field": "Status", "op": "eq", "value": "dONE" }])).await;
    assert_eq!(titles(&structured(&filtered)["items"]), vec!["Beta"]);

    // `contains` takes one value; several values belong to `contains_any`.
    let added = call_tool(
        &host,
        Some(&target),
        "add_collection_column",
        json!({
            "collectionPath": "tasks",
            "column": { "name": "Tags", "type": "multi_select", "options": [{ "name": "Red" }, { "name": "Blue" }] }
        }),
    )
    .await;
    structured(&added);
    let refused = |result: &ToolCallResult, replacement: &str| {
        assert_eq!(error_code(result), "SVODE_ERROR");
        let message = result.structured_content.as_ref().unwrap()["error"]["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            message.contains("takes one value") && message.contains(replacement),
            "{message}"
        );
    };
    refused(
        &query(json!([{ "field": "Tags", "op": "contains", "values": ["Red", "Blue"] }])).await,
        "contains_any",
    );
    let schema_before = read(&fixture, "tasks/schema.yaml");
    refused(
        &call_tool(
            &host,
            Some(&target),
            "update_collection_view",
            json!({
                "collectionPath": "tasks",
                "viewName": "Table",
                "patch": { "filter": [{ "field": "Tags", "op": "not_contains", "value": ["Red", "Blue"] }] }
            }),
        )
        .await,
        "not_contains_any",
    );
    refused(
        &call_tool(
            &host,
            Some(&target),
            "add_collection_view",
            json!({
                "collectionPath": "tasks",
                "view": {
                    "type": "table",
                    "name": "Tagged",
                    "filter": [{ "field": "Tags", "op": "contains", "values": ["Red", "Blue"] }]
                }
            }),
        )
        .await,
        "contains_any",
    );
    assert_eq!(read(&fixture, "tasks/schema.yaml"), schema_before);
    let any =
        query(json!([{ "field": "Tags", "op": "contains_any", "values": ["Red", "Blue"] }])).await;
    assert!(titles(&structured(&any)["items"]).is_empty());
}

#[tokio::test]
async fn search_and_knowledge_stay_inside_the_frozen_scope() {
    let fixture = index_fixture();
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let root = root_target(&fixture);
    let child = child_target(&fixture);

    let paths = |result: &ToolCallResult| {
        structured(result)["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["path"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let root_search = call_tool(
        &host,
        Some(&root),
        "search_pages",
        json!({ "query": "Needle" }),
    )
    .await;
    assert_eq!(paths(&root_search), vec!["notes.md"]);
    let child_search = call_tool(
        &host,
        Some(&child),
        "search_pages",
        json!({ "query": "Needle", "limit": 0 }),
    )
    .await;
    assert_eq!(paths(&child_search), vec!["brief.md"]);
    assert_eq!(structured(&child_search)["limit"], 1);
    let explicit_root = call_tool(
        &host,
        Some(&child),
        "search_pages",
        json!({ "query": "Needle", "spaceId": "root" }),
    )
    .await;
    assert_eq!(paths(&explicit_root), vec!["notes.md"]);

    let knowledge = call_tool(
        &host,
        Some(&child),
        "search_knowledge",
        json!({ "query": "Needle" }),
    )
    .await;
    let knowledge = structured(&knowledge);
    assert_eq!(
        knowledge["scope"],
        json!({ "kind": "space", "spaceId": "child" })
    );
    let node_ids = knowledge["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["nodeId"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert!(!node_ids.is_empty());
    assert!(
        node_ids.iter().all(|id| id.contains(":child:")),
        "{node_ids:?}"
    );
    assert!(knowledge["freshness"].is_array());
    assert!(knowledge["status"].is_string());

    let node = call_tool(
        &host,
        Some(&root),
        "get_knowledge_node",
        json!({ "nodeId": "page:root:notes.md" }),
    )
    .await;
    assert_eq!(structured(&node)["node"]["source"]["path"], "notes.md");
    let sibling = call_tool(
        &host,
        Some(&root),
        "get_knowledge_node",
        json!({ "nodeId": "page:child:brief.md" }),
    )
    .await;
    assert_eq!(error_code(&sibling), "KNOWLEDGE_NODE_NOT_FOUND");

    let neighbors = call_tool(
        &host,
        Some(&root),
        "get_knowledge_neighbors",
        json!({ "nodeId": "page:root:notes.md", "limit": 1 }),
    )
    .await;
    let neighbors = structured(&neighbors);
    assert_eq!(neighbors["limit"], 1);
    assert!(neighbors["neighbors"].as_array().unwrap().len() <= 1);

    let related = call_tool(
        &host,
        Some(&root),
        "get_related_context",
        json!({ "query": "Needle", "textBudget": 100 }),
    )
    .await;
    let related = structured(&related);
    assert_eq!(related["textBudget"], 100);
    assert!(related["usedBudget"].as_u64().unwrap() <= 100);

    let status = call_tool(
        &host,
        Some(&root),
        "get_knowledge_status",
        json!({ "scope": "project" }),
    )
    .await;
    let status = structured(&status);
    assert_eq!(status["scope"], json!({ "kind": "project" }));
    assert_eq!(status["counts"]["totalPools"], 2);
    assert_eq!(status["counts"]["readablePools"], 2);

    for (tool, args, code) in [
        (
            "search_knowledge",
            json!({ "query": "x", "scope": "project", "spaceId": "child" }),
            "INVALID_KNOWLEDGE_SCOPE",
        ),
        (
            "search_knowledge",
            json!({ "query": "x", "spaceId": "missing" }),
            "SPACE_NOT_FOUND",
        ),
        (
            "search_knowledge",
            json!({ "query": "x", "limit": 51 }),
            "INVALID_KNOWLEDGE_LIMIT",
        ),
        (
            "get_related_context",
            json!({ "query": "x", "textBudget": 16_001 }),
            "INVALID_KNOWLEDGE_LIMIT",
        ),
        (
            "get_knowledge_node",
            json!({ "nodeId": "page:root:../secret.md" }),
            "INVALID_KNOWLEDGE_NODE_ID",
        ),
        (
            "search_knowledge",
            json!({ "query": "   " }),
            "INVALID_KNOWLEDGE_QUERY",
        ),
    ] {
        let result = call_tool(&host, Some(&root), tool, args).await;
        assert_eq!(error_code(&result), code, "{tool}");
    }
}

#[tokio::test]
async fn schema_and_view_changes_authorize_the_planned_set_and_return_the_normalized_schema() {
    let fixture = index_fixture();
    let project = fixture.project.clone();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);

    let added = call_tool(
        &host,
        Some(&target),
        "add_collection_column",
        json!({
            "collectionPath": "tasks",
            "column": { "name": "Sprint", "type": "relation", "relation": "sprints", "two_way": "Tasks" }
        }),
    )
    .await;
    let added = structured(&added);
    assert!(changed(added).contains(&"sprints/schema.yaml".to_string()));
    assert!(changed(added).contains(&"tasks/schema.yaml".to_string()));
    assert!(
        added["schema"]["columns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|column| column["name"] == "Sprint")
    );
    assert!(read(&fixture, "sprints/schema.yaml").contains("name: Tasks"));
    assert!(host.authorized().contains(&project));

    let updated = call_tool(
        &host,
        Some(&target),
        "update_collection_column",
        json!({ "collectionPath": "tasks", "columnName": "Points", "patch": { "min": 0 } }),
    )
    .await;
    assert!(read(&fixture, "tasks/schema.yaml").contains("min: 0"));
    assert_eq!(changed(structured(&updated)), vec!["tasks/schema.yaml"]);

    let deleted = call_tool(
        &host,
        Some(&target),
        "delete_collection_column",
        json!({ "collectionPath": "tasks", "columnName": "Points", "deleteValues": true }),
    )
    .await;
    assert!(changed(structured(&deleted)).contains(&"tasks/alpha.md".to_string()));
    assert!(!read(&fixture, "tasks/alpha.md").contains("Points"));

    let view = call_tool(
        &host,
        Some(&target),
        "add_collection_view",
        json!({
            "collectionPath": "tasks",
            "view": { "type": "table", "name": "Board" }
        }),
    )
    .await;
    let views = structured(&view)["schema"]["views"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(views.len(), 2);
    let before = read(&fixture, "tasks/schema.yaml");
    let incompatible = call_tool(
        &host,
        Some(&target),
        "add_collection_view",
        json!({
            "collectionPath": "tasks",
            "view": { "type": "board", "name": "Bad", "group_by": "Status" }
        }),
    )
    .await;
    assert!(incompatible.is_error);
    assert_eq!(before, read(&fixture, "tasks/schema.yaml"));
    let renamed = call_tool(
        &host,
        Some(&target),
        "update_collection_view",
        json!({ "collectionPath": "tasks", "viewName": "Board", "patch": { "name": "Kanban" } }),
    )
    .await;
    assert!(structured(&renamed)["schema"]["views"][1]["name"] == "Kanban");
    assert_ne!(before, read(&fixture, "tasks/schema.yaml"));
    let removed = call_tool(
        &host,
        Some(&target),
        "delete_collection_view",
        json!({ "collectionPath": "tasks", "viewName": "Kanban" }),
    )
    .await;
    assert_eq!(
        structured(&removed)["schema"]["views"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let schema_before = read(&fixture, "tasks/schema.yaml");
    let denied = FixtureHost::denying_mutations();
    for (tool, args) in [
        (
            "add_collection_column",
            json!({ "collectionPath": "tasks", "column": { "name": "Extra", "type": "text" } }),
        ),
        (
            "update_collection_column",
            json!({ "collectionPath": "tasks", "columnName": "Status", "patch": { "color": "red" } }),
        ),
        (
            "delete_collection_column",
            json!({ "collectionPath": "tasks", "columnName": "Status" }),
        ),
        (
            "add_collection_view",
            json!({ "collectionPath": "tasks", "view": { "type": "table", "name": "Other" } }),
        ),
        (
            "update_collection_view",
            json!({ "collectionPath": "tasks", "viewName": "Table", "patch": { "name": "T" } }),
        ),
        (
            "delete_collection_view",
            json!({ "collectionPath": "tasks", "viewName": "Table" }),
        ),
    ] {
        let result = call_tool(&denied, Some(&target), tool, args).await;
        assert_eq!(error_code(&result), "REPOSITORY_ACCESS_DENIED", "{tool}");
    }
    assert_eq!(schema_before, read(&fixture, "tasks/schema.yaml"));
}

#[tokio::test]
async fn select_columns_are_added_without_options() {
    let fixture = index_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);

    for (name, kind) in [("Choice", "select"), ("Tags", "multi_select")] {
        let added = call_tool(
            &host,
            Some(&target),
            "add_collection_column",
            json!({ "collectionPath": "tasks", "column": { "name": name, "type": kind } }),
        )
        .await;
        assert!(!added.is_error, "{kind}");
    }

    let schema = call_tool(
        &host,
        Some(&target),
        "get_collection_schema",
        json!({ "collectionPath": "tasks" }),
    )
    .await;
    let columns = structured(&schema)["schema"]["columns"].as_array().unwrap();
    for name in ["Choice", "Tags"] {
        let column = columns
            .iter()
            .find(|column| column["name"] == name)
            .unwrap();
        assert_eq!(column["options"], json!([]), "{name}");
    }
}

#[tokio::test]
async fn collection_schema_keeps_keys_of_a_newer_svode_version() {
    let fixture = index_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    write(
        &fixture.project.join("tasks/schema.yaml"),
        "x_root: { mode: strict }\ncolumns:\n  - name: Status\n    type: text\n    x_column: 7\nviews:\n  - type: table\n    name: Table\n    x_view: [a, b]\n",
    );

    let schema = call_tool(
        &host,
        Some(&target),
        "get_collection_schema",
        json!({ "collectionPath": "tasks" }),
    )
    .await;
    let schema = &structured(&schema)["schema"];
    assert_eq!(schema["x_root"], json!({ "mode": "strict" }));
    assert_eq!(schema["columns"][0]["x_column"], 7);
    assert_eq!(schema["views"][0]["x_view"], json!(["a", "b"]));

    let added = call_tool(
        &host,
        Some(&target),
        "add_collection_column",
        json!({
            "collectionPath": "tasks",
            "column": { "name": "Extra", "type": "text", "x_input": "dropped" }
        }),
    )
    .await;
    assert!(!added.is_error);
    assert_eq!(
        read(&fixture, "tasks/schema.yaml"),
        "columns:\n- name: Status\n  type: text\n  x_column: 7\n- name: Extra\n  type: text\nviews:\n- type: table\n  name: Table\n  visible_fields:\n  - title\n  x_view:\n  - a\n  - b\nx_root:\n  mode: strict\n"
    );
}

#[tokio::test]
async fn collection_values_of_a_newer_svode_version_are_marked_and_refused_by_meaning() {
    let fixture = index_fixture();
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);
    let schema_yaml = "columns:\n  - name: Status\n    type: text\n    color: teal\n  - name: Points\n    type: number\n  - name: Score\n    type: formula\n    expression: Points * 2\nviews:\n  - type: table\n    name: Table\n  - type: timeline\n    name: Roadmap\n    lanes: Status\n";
    write(&fixture.project.join("tasks/schema.yaml"), schema_yaml);

    let schema = call(
        "get_collection_schema",
        json!({ "collectionPath": "tasks" }),
    )
    .await;
    let schema = &structured(&schema)["schema"];
    assert_eq!(
        schema["newer_svode"],
        json!({ "columns": ["Score"], "views": ["Roadmap"] })
    );
    assert_eq!(schema["columns"][0]["color"], "teal");
    assert_eq!(schema["columns"][2]["type"], "formula");
    assert_eq!(schema["columns"][2]["expression"], "Points * 2");
    assert_eq!(schema["views"][1]["lanes"], "Status");

    let refused = |result: &ToolCallResult| {
        let error = &result.structured_content.as_ref().unwrap()["error"];
        assert_eq!(error_code(result), "SVODE_ERROR");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("newer Svode version") && !message.contains("schema error"),
            "{message}"
        );
    };
    for query in [
        json!({ "collectionPath": "tasks", "filter": [{ "field": "Score", "op": "eq", "value": 6 }] }),
        json!({ "collectionPath": "tasks", "sort": [{ "field": "Score" }] }),
    ] {
        refused(&call("query_collection_items", query).await);
    }
    let before = read(&fixture, "tasks/alpha.md");
    refused(
        &call(
            "update_collection_item_fields",
            json!({ "path": "tasks/alpha.md", "fields": { "Score": 7 } }),
        )
        .await,
    );
    refused(
        &call(
            "update_collection_column",
            json!({ "collectionPath": "tasks", "columnName": "Score", "patch": {} }),
        )
        .await,
    );
    refused(
        &call(
            "update_collection_view",
            json!({ "collectionPath": "tasks", "viewName": "Roadmap", "patch": {} }),
        )
        .await,
    );
    assert_eq!(read(&fixture, "tasks/alpha.md"), before);
    assert_eq!(read(&fixture, "tasks/schema.yaml"), schema_yaml);

    // Other properties keep working and the writes keep the newer values.
    let filtered = call(
        "query_collection_items",
        json!({ "collectionPath": "tasks", "filter": [{ "field": "Points", "op": "gt", "value": 2 }] }),
    )
    .await;
    assert_eq!(titles(&structured(&filtered)["items"]), vec!["Alpha"]);
    let added = call(
        "add_collection_column",
        json!({ "collectionPath": "tasks", "column": { "name": "Extra", "type": "text" } }),
    )
    .await;
    assert!(!added.is_error, "{:?}", added.structured_content);
    let written = read(&fixture, "tasks/schema.yaml");
    assert!(
        written.contains("color: teal")
            && written.contains("type: formula\n  expression: Points * 2")
            && written.contains("type: timeline\n  lanes: Status")
            && !written.contains("newer_svode"),
        "{written}"
    );
    let input = call(
        "add_collection_column",
        json!({ "collectionPath": "tasks", "column": { "name": "Calc", "type": "formula" } }),
    )
    .await;
    assert!(input.is_error);
}

#[tokio::test]
async fn integrity_git_status_and_actors_read_through_the_host_runtime() {
    let fixture = index_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);

    let integrity = call_tool(
        &host,
        Some(&target),
        "validate_collection_integrity",
        json!({}),
    )
    .await;
    let integrity = structured(&integrity);
    assert_eq!(integrity["errorCount"], 0);
    assert!(integrity["collectionPath"].is_null());
    let escaped = call_tool(
        &host,
        Some(&target),
        "validate_collection_integrity",
        json!({ "collectionPath": "../x" }),
    )
    .await;
    assert!(escaped.is_error);

    write(&fixture.project.join("notes.md"), "changed");
    let status = call_tool(&host, Some(&target), "get_git_status", json!({})).await;
    let status = &structured(&status)["status"];
    assert_eq!(status["hasUnstaged"], true);
    let listed = status["files"].as_array().unwrap().len();
    assert_eq!(status["totalFiles"], listed);
    assert_eq!(status["omittedFiles"], 0);
    assert!(
        status["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "notes.md")
    );

    let actors = call_tool(&host, Some(&target), "list_actors", json!({})).await;
    let actors = structured(&actors)["actors"].as_array().unwrap().clone();
    let agent = actors
        .iter()
        .find(|actor| actor["email"] == "agent@example.com")
        .unwrap();
    assert_eq!(agent["name"], "Agent");
    assert_eq!(agent["commitCount"], 1);
    assert_eq!(agent["isMe"], true);

    // None of the family routes through the host handlers any more.
    let limited = FixtureHost::serving(&FIRST_SLICE_TOOLS);
    for name in INDEX_BACKED_TOOLS {
        let result = call_tool(&limited, Some(&target), name, json!({})).await;
        assert_eq!(error_code(&result), "UNKNOWN_TOOL", "{name}");
    }
}

const STRUCTURAL_TOOLS: [&str; 11] = [
    "delete_page",
    "delete_collection_item",
    "delete_collection",
    "rename_content",
    "move_content",
    "reorder_content",
    "reorder_spaces",
    "convert_page_to_leaf",
    "convert_to_collection",
    "create_collection",
    "import_asset",
];

/// Committed fixture for structural actions: a link source, dir-backed
/// Pages, a Collection whose items relate to a second Collection and a
/// registered child Space.
fn structure_fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project").canonicalize_or_create();
    write(
        &project.join(".svode/config.json"),
        &json!({
            "name": "Project",
            "spaces": [{ "id": "child", "path": "child", "repo": null }]
        })
        .to_string(),
    );
    write(
        &project.join("child/.svode/config.json"),
        &json!({ "name": "Child" }).to_string(),
    );
    for (path, source) in [
        ("README.md", "---\ntitle: Project\n---\n"),
        ("leaf.md", "---\ntitle: Leaf\n---\nLeaf body\n"),
        ("notes.md", "---\ntitle: Notes\n---\n[Leaf](leaf.md)\n"),
        ("hub.md", "---\ntitle: Hub\n---\n[Plan](drafts/plan.md)\n"),
        ("drafts/plan.md", "---\ntitle: Plan\n---\n"),
        ("archive/README.md", "---\ntitle: Archive\n---\n"),
        ("archive/a.md", "---\ntitle: A\n---\n"),
        ("archive/b.md", "---\ntitle: B\n---\n"),
        ("solo/README.md", "---\ntitle: Solo\n---\nSolo body\n"),
        ("solo/.gitkeep", ""),
        ("solo/.DS_Store", "finder"),
        (
            "tasks/schema.yaml",
            "columns:\n  - name: Sprint\n    type: relation\n    relation: sprints\nviews: []\n",
        ),
        ("tasks/README.md", "---\ntitle: Tasks\n---\n"),
        (
            "tasks/alpha.md",
            "---\ntitle: Alpha\nSprint: one.md\n---\nAlpha body\n",
        ),
        ("sprints/schema.yaml", "columns: []\nviews: []\n"),
        ("sprints/README.md", "---\ntitle: Sprints\n---\n"),
        ("sprints/one.md", "---\ntitle: One\n---\n"),
        ("sprints/two.md", "---\ntitle: Two\n---\n"),
        ("child/README.md", "---\ntitle: Child\n---\n"),
    ] {
        write(&project.join(path), source);
    }
    git(&project, &["init", "-q"]);
    git(&project, &["config", "user.email", "agent@example.com"]);
    git(&project, &["config", "user.name", "Agent"]);
    git(&project, &["config", "maintenance.auto", "false"]);
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "fixture"]);
    Fixture {
        _temp: temp,
        project,
    }
}

fn commit_count(fixture: &Fixture) -> String {
    let output = Command::new("git")
        .args(["rev-list", "--count", "HEAD"])
        .current_dir(&fixture.project)
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// Every source file of the project outside `.git` and the index, with its
/// contents.
fn source_snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy();
            if name == ".git" || name.starts_with("index.db") {
                continue;
            }
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
    }
    files.sort();
    files
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|path| path.as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn structural_actions_keep_link_relation_order_and_conversion_effects() {
    let fixture = structure_fixture();
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);

    let renamed = call_tool(
        &host,
        Some(&target),
        "rename_content",
        json!({ "from": "drafts", "to": "Final" }),
    )
    .await;
    let renamed = structured(&renamed);
    assert_eq!(renamed["newPath"], "Final");
    assert!(read(&fixture, "hub.md").contains("(Final/plan.md)"));
    assert!(changed(renamed).contains(&"hub.md".to_string()));
    assert!(changed(renamed).contains(&"Final/plan.md".to_string()));
    assert!(strings(&renamed["touchedPaths"]["backlinks"]).contains(&"hub.md".to_string()));

    let moved = call_tool(
        &host,
        Some(&target),
        "move_content",
        json!({ "from": "leaf.md", "toParent": "archive" }),
    )
    .await;
    let moved = structured(&moved);
    assert_eq!(moved["newPath"], "archive/leaf.md");
    assert!(fixture.project.join("archive/leaf.md").is_file());
    assert!(read(&fixture, "notes.md").contains("archive/leaf.md"));

    let reordered = call_tool(
        &host,
        Some(&target),
        "reorder_content",
        json!({
            "parentPath": "archive/README.md",
            "orderedChildren": ["archive/b.md", "archive/leaf.md", "archive/a.md"]
        }),
    )
    .await;
    let reordered = structured(&reordered);
    assert_eq!(reordered["parentPath"], "archive");
    assert_eq!(changed(reordered), vec![".svode/order.json"]);
    let order = read(&fixture, ".svode/order.json");
    let invalid = call_tool(
        &host,
        Some(&target),
        "reorder_content",
        json!({ "parentPath": "archive/README.md", "orderedChildren": ["archive/a.md"] }),
    )
    .await;
    assert!(invalid.is_error);
    assert_eq!(read(&fixture, ".svode/order.json"), order);

    let leaf = call_tool(
        &host,
        Some(&target),
        "convert_page_to_leaf",
        json!({ "path": "solo/README.md" }),
    )
    .await;
    let leaf = structured(&leaf);
    assert_eq!(leaf["newPath"], "solo.md");
    assert_eq!(leaf["page"]["path"], "solo.md");
    assert!(changed(leaf).contains(&"solo/.gitkeep".to_string()));
    assert!(strings(&leaf["affectedProjectPaths"]).contains(&"solo/.gitkeep".to_string()));
    assert!(changed(leaf).contains(&"solo/.DS_Store".to_string()));
    assert!(strings(&leaf["affectedProjectPaths"]).contains(&"solo/.DS_Store".to_string()));
    assert!(!fixture.project.join("solo").exists());
    assert!(read(&fixture, "solo.md").contains("Solo body"));

    let collection = call_tool(
        &host,
        Some(&target),
        "convert_to_collection",
        json!({ "path": "notes.md" }),
    )
    .await;
    let collection = structured(&collection);
    assert_eq!(collection["collectionPath"], "notes");
    assert_eq!(collection["readmePath"], "notes/README.md");
    assert_eq!(collection["schemaPath"], "notes/schema.yaml");
    assert!(fixture.project.join("notes/schema.yaml").is_file());
    let again = call_tool(
        &host,
        Some(&target),
        "convert_to_collection",
        json!({ "path": "notes/README.md" }),
    )
    .await;
    assert_eq!(error_code(&again), "INVALID_COLLECTION_CONVERSION");

    let wrong_owner = call_tool(
        &host,
        Some(&target),
        "delete_page",
        json!({ "path": "tasks/alpha.md" }),
    )
    .await;
    assert_eq!(error_code(&wrong_owner), "NOT_A_STANDALONE_PAGE");
    let item = call_tool(
        &host,
        Some(&target),
        "delete_collection_item",
        json!({ "path": "sprints/one.md" }),
    )
    .await;
    let item = structured(&item);
    assert!(strings(&item["deletedPaths"]).contains(&"sprints/one.md".to_string()));
    assert!(strings(&item["cascadeTouched"]).contains(&"tasks/alpha.md".to_string()));
    assert!(!read(&fixture, "tasks/alpha.md").contains("one.md"));

    let page = call_tool(
        &host,
        Some(&target),
        "delete_page",
        json!({ "path": "archive/a.md" }),
    )
    .await;
    assert_eq!(structured(&page)["deletedRoot"], "archive/a.md");
    let deleted = call_tool(
        &host,
        Some(&target),
        "delete_collection",
        json!({ "collectionPath": "sprints" }),
    )
    .await;
    assert!(!deleted.is_error, "{:?}", deleted.structured_content);
    assert!(!fixture.project.join("sprints/README.md").exists());

    let pinned_root = call_tool(
        &host,
        Some(&target),
        "reorder_spaces",
        json!({ "orderedSpaceIds": ["root"] }),
    )
    .await;
    assert_eq!(error_code(&pinned_root), "INVALID_SPACE_ORDER");
    let unknown = call_tool(
        &host,
        Some(&target),
        "reorder_spaces",
        json!({ "orderedSpaceIds": ["child", "ghost"] }),
    )
    .await;
    assert!(unknown.is_error);
    let same = call_tool(
        &host,
        Some(&target),
        "reorder_spaces",
        json!({ "orderedSpaceIds": ["child"] }),
    )
    .await;
    assert!(changed(structured(&same)).is_empty());

    assert_eq!(commit_count(&fixture), "1");
}

#[tokio::test]
async fn collection_create_is_one_action_without_an_empty_collection_on_invalid_data() {
    let fixture = write_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);

    let created = call_tool(
        &host,
        Some(&target),
        "create_collection",
        json!({
            "parentPath": "",
            "title": "Backlog",
            "columns": [{ "name": "Owner", "type": "text" }]
        }),
    )
    .await;
    let created = structured(&created);
    assert_eq!(created["collectionPath"], "Backlog");
    assert_eq!(created["collection"]["path"], "Backlog/README.md");
    assert_eq!(created["schema"]["columns"][0]["name"], "Owner");
    assert_eq!(
        created["schema"]["views"][0]["visible_fields"],
        json!(["title", "Owner"])
    );
    assert!(changed(created).contains(&"Backlog/schema.yaml".to_string()));

    let nested = call_tool(
        &host,
        Some(&target),
        "create_collection",
        json!({ "parentPath": "leaf.md", "title": "Inside", "columns": [], "views": [] }),
    )
    .await;
    let nested = structured(&nested);
    assert_eq!(nested["collectionPath"], "leaf/Inside");
    assert_eq!(nested["schema"]["views"], json!([]));

    write(&fixture.project.join("drafts/Ship.md"), "Ship body\n");
    let suffixed = call_tool(
        &host,
        Some(&target),
        "create_collection",
        json!({ "parentPath": "", "title": "Drafts" }),
    )
    .await;
    let suffixed = structured(&suffixed);
    assert_eq!(suffixed["collectionPath"], "Drafts-1");
    assert_eq!(suffixed["collection"]["meta"]["title"], "Drafts");
    assert_eq!(
        suffixed["warnings"][0]["kind"],
        "filename_collision_allocated"
    );
    assert_eq!(suffixed["warnings"][0]["path"], "Drafts-1/README.md");
    assert_eq!(read(&fixture, "drafts/Ship.md"), "Ship body\n");

    let invalid = call_tool(
        &host,
        Some(&target),
        "create_collection",
        json!({
            "parentPath": "",
            "title": "Broken",
            "columns": [{ "name": "Link", "type": "relation", "relation": "missing" }]
        }),
    )
    .await;
    assert!(invalid.is_error);
    assert!(!fixture.project.join("Broken").exists());
    assert!(!fixture.project.join("Broken.md").exists());

    let legacy = call_tool(
        &host,
        Some(&target),
        "create_collection",
        json!({ "path": "Legacy", "parentPath": "", "title": "Legacy" }),
    )
    .await;
    assert_eq!(error_code(&legacy), "SERIALIZATION_ERROR");
    assert!(!fixture.project.join("Legacy").exists());
}

#[tokio::test]
async fn structural_and_import_actions_authorize_before_the_first_write() {
    let fixture = structure_fixture();
    let denied = indexed_host(&fixture, FixtureHost::denying_mutations()).await;
    let target = root_target(&fixture);
    let photo = fixture.project.parent().unwrap().join("photo.png");
    fs::write(&photo, b"image").unwrap();
    let before = source_snapshot(&fixture.project);

    for (name, args) in [
        ("delete_page", json!({ "path": "leaf.md" })),
        (
            "delete_collection_item",
            json!({ "path": "sprints/one.md" }),
        ),
        ("delete_collection", json!({ "collectionPath": "sprints" })),
        ("rename_content", json!({ "from": "drafts", "to": "Final" })),
        (
            "move_content",
            json!({ "from": "leaf.md", "toParent": "archive" }),
        ),
        (
            "reorder_content",
            json!({ "parentPath": "archive/README.md", "orderedChildren": ["archive/b.md", "archive/a.md"] }),
        ),
        ("reorder_spaces", json!({ "orderedSpaceIds": ["child"] })),
        ("convert_page_to_leaf", json!({ "path": "solo/README.md" })),
        ("convert_to_collection", json!({ "path": "notes.md" })),
        (
            "create_collection",
            json!({ "parentPath": "", "title": "Backlog" }),
        ),
        (
            "import_asset",
            json!({ "contentPath": "notes.md", "sourcePath": photo.to_string_lossy() }),
        ),
    ] {
        let result = call_tool(&denied, Some(&target), name, args).await;
        assert_eq!(error_code(&result), "REPOSITORY_ACCESS_DENIED", "{name}");
    }

    assert_eq!(source_snapshot(&fixture.project), before);
    assert!(
        denied
            .authorized()
            .iter()
            .all(|repository| repository == &fixture.project)
    );
    assert!(denied.deliveries.lock().unwrap().is_empty());

    let limited = FixtureHost::serving(&FIRST_SLICE_TOOLS);
    for name in STRUCTURAL_TOOLS {
        let result = call_tool(&limited, Some(&target), name, json!({})).await;
        assert_eq!(error_code(&result), "UNKNOWN_TOOL", "{name}");
    }
}

/// rename_content renames only a folder without a title: titled content
/// is routed to a title change and any other target is refused, both before
/// planning, authorization or any write.
#[tokio::test]
async fn rename_content_refuses_titled_and_unsupported_targets_with_stable_codes() {
    let fixture = structure_fixture();
    let denied = indexed_host(&fixture, FixtureHost::denying_mutations()).await;
    let target = root_target(&fixture);
    write(&fixture.project.join("archive/photo.png"), "image");
    write(&fixture.project.join(".assets/old.png"), "image");
    let before = source_snapshot(&fixture.project);

    for (from, to, code, named) in [
        (
            "leaf.md",
            "Plan.md",
            "TITLE_RENAME_REQUIRED",
            "update_page_metadata",
        ),
        (
            "solo",
            "Single",
            "TITLE_RENAME_REQUIRED",
            "update_page_metadata",
        ),
        (
            "solo/README.md",
            "solo/Single.md",
            "TITLE_RENAME_REQUIRED",
            "update_page_metadata",
        ),
        (
            "tasks/alpha.md",
            "tasks/beta.md",
            "TITLE_RENAME_REQUIRED",
            "update_collection_item_fields",
        ),
        (
            "tasks",
            "jobs",
            "TITLE_RENAME_REQUIRED",
            "update_collection_metadata",
        ),
        (
            "tasks/README.md",
            "tasks/Jobs.md",
            "TITLE_RENAME_REQUIRED",
            "update_collection_metadata",
        ),
        (
            "archive/photo.png",
            "archive/cover.png",
            "UNSUPPORTED_RENAME_TARGET",
            "folders without a title",
        ),
        ("child", "kid", "UNSUPPORTED_RENAME_TARGET", "child Space"),
        (
            ".assets/old.png",
            ".assets/new.png",
            "UNSUPPORTED_RENAME_TARGET",
            "system paths",
        ),
    ] {
        let result = call_tool(
            &denied,
            Some(&target),
            "rename_content",
            json!({ "from": from, "to": to }),
        )
        .await;
        assert_eq!(error_code(&result), code, "{from}");
        assert!(format!("{result:?}").contains(named), "{from}: {result:?}");
    }

    assert_eq!(source_snapshot(&fixture.project), before);
    assert!(denied.authorized().is_empty());
    assert!(denied.deliveries.lock().unwrap().is_empty());
}

/// DF-260 R1, R2, R5: a Collection without a README has no title, so
/// rename_content renames it by path and rewrites the relation schema that
/// targets it, while update_collection_metadata refuses it with
/// FILE_NOT_FOUND naming the cause and the rename by path.
#[tokio::test]
async fn rename_content_renames_a_collection_without_readme_by_path() {
    let fixture = structure_fixture();
    let project = &fixture.project;
    fs::remove_file(project.join("sprints/README.md")).unwrap();
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);
    let before = source_snapshot(project);

    let refused = call_tool(
        &host,
        Some(&target),
        "update_collection_metadata",
        json!({ "collectionPath": "sprints", "title": "Cycles" }),
    )
    .await;
    assert_eq!(error_code(&refused), "FILE_NOT_FOUND");
    let message = format!("{refused:?}");
    for phrase in [
        "sprints/README.md",
        "The Collection sprints has no README",
        "rename_content",
        "svode content rename --path sprints",
    ] {
        assert!(message.contains(phrase), "{phrase}: {message}");
    }
    assert_eq!(source_snapshot(project), before);

    let renamed = call_tool(
        &host,
        Some(&target),
        "rename_content",
        json!({ "from": "sprints", "to": "cycles" }),
    )
    .await;
    let renamed = structured(&renamed);
    assert_eq!(renamed["oldPath"], "sprints");
    assert_eq!(renamed["newPath"], "cycles");
    assert!(!project.join("sprints").exists());
    assert!(project.join("cycles/schema.yaml").is_file());
    assert!(project.join("cycles/one.md").is_file());
    assert!(!project.join("cycles/README.md").exists());
    assert!(read(&fixture, "tasks/schema.yaml").contains("relation: cycles"));
    assert!(read(&fixture, "tasks/alpha.md").contains("Sprint: one.md"));
    let changed = changed(renamed);
    for path in ["tasks/schema.yaml", "cycles/one.md", "cycles/schema.yaml"] {
        assert!(changed.contains(&path.to_string()), "{path}: {changed:?}");
    }

    let titled = call_tool(
        &host,
        Some(&target),
        "rename_content",
        json!({ "from": "tasks", "to": "jobs" }),
    )
    .await;
    assert_eq!(error_code(&titled), "TITLE_RENAME_REQUIRED");
}

/// A write addressed through the root Space at a path of the registered
/// child Space is refused with PATH_IN_OTHER_SPACE before any write;
/// read_page and rename_content keep their own codes.
#[tokio::test]
async fn writes_through_the_root_space_refuse_paths_of_a_child_space() {
    let fixture = structure_fixture();
    let project = &fixture.project;
    write(
        &project.join("child/spec.md"),
        "---\ntitle: Spec\n---\nSpec body\n",
    );
    write(
        &project.join("child/board/schema.yaml"),
        "columns: []\nviews: []\n",
    );
    write(
        &project.join("child/board/README.md"),
        "---\ntitle: Board\n---\n",
    );
    let photo = fixture._temp.path().join("photo.png");
    write(&photo, "image");
    // Repository access is granted: the refusal comes from the rule itself.
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);
    let before = source_snapshot(project);
    let spec_version = version(project, "child/spec.md");

    for (name, args) in [
        ("delete_page", json!({ "path": "child/README.md" })),
        ("delete_page", json!({ "path": "child/spec.md" })),
        (
            "delete_collection",
            json!({ "collectionPath": "child/board" }),
        ),
        (
            "move_content",
            json!({ "from": "child/spec.md", "toParent": "" }),
        ),
        (
            "move_content",
            json!({ "from": "leaf.md", "toParent": "child" }),
        ),
        (
            "create_page",
            json!({ "parentPath": "child", "title": "From root" }),
        ),
        (
            "update_page_metadata",
            json!({ "path": "child/spec.md", "title": "Renamed" }),
        ),
        (
            "update_page_metadata",
            json!({ "path": "child/README.md", "icon": "X" }),
        ),
        (
            "write_page",
            json!({ "path": "child/spec.md", "content": "Replaced\n", "sourceVersion": spec_version }),
        ),
        ("convert_to_collection", json!({ "path": "child" })),
        ("convert_to_collection", json!({ "path": "child/spec.md" })),
        (
            "import_asset",
            json!({ "contentPath": "child/spec.md", "sourcePath": photo.to_string_lossy() }),
        ),
    ] {
        let result = call_tool(&host, Some(&target), name, args.clone()).await;
        assert_eq!(error_code(&result), "PATH_IN_OTHER_SPACE", "{name} {args}");
        let message = format!("{result:?}");
        assert!(message.contains("Space child"), "{name}: {message}");
    }
    let read = call_tool(
        &host,
        Some(&target),
        "read_page",
        json!({ "path": "child/spec.md" }),
    )
    .await;
    assert_eq!(error_code(&read), "NOT_A_STANDALONE_PAGE");
    let rename = call_tool(
        &host,
        Some(&target),
        "rename_content",
        json!({ "from": "child", "to": "kid" }),
    )
    .await;
    assert_eq!(error_code(&rename), "UNSUPPORTED_RENAME_TARGET");

    let after = source_snapshot(project);
    let changed: Vec<_> = after
        .iter()
        .filter(|entry| !before.contains(entry))
        .chain(before.iter().filter(|entry| !after.contains(entry)))
        .map(|(path, _)| path.clone())
        // The repository write lock is a local runtime file, not content.
        .filter(|path| !path.ends_with(".svode/write.lock"))
        .collect();
    assert!(changed.is_empty(), "{changed:?}");
    assert!(host.deliveries.lock().unwrap().is_empty());

    // The same write through the child Space is not refused by the rule.
    let deleted = call_tool(
        &host,
        Some(&target),
        "delete_page",
        json!({ "spaceId": "child", "path": "spec.md" }),
    )
    .await;
    assert!(!deleted.is_error, "{:?}", deleted.structured_content);
    assert!(!project.join("child/spec.md").exists());
    assert!(project.join("child/.svode/config.json").is_file());
}

/// A schema change of a Collection of the registered child Space,
/// addressed through the root Space, is refused with PATH_IN_OTHER_SPACE
/// before any write; through the child Space it applies.
#[tokio::test]
async fn schema_changes_through_the_root_space_refuse_a_collection_of_a_child_space() {
    let fixture = structure_fixture();
    let project = &fixture.project;
    write(
        &project.join("child/board/schema.yaml"),
        "columns:\n  - { name: Status, type: text }\nviews:\n  - { type: table, name: Table }\n",
    );
    write(
        &project.join("child/board/README.md"),
        "---\ntitle: Board\n---\n",
    );
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);
    let calls = |collection: &str| {
        [
            (
                "add_collection_column",
                json!({ "collectionPath": collection, "column": { "name": "Extra", "type": "text" } }),
            ),
            (
                "update_collection_column",
                json!({ "collectionPath": collection, "columnName": "Status", "patch": { "color": "red" } }),
            ),
            (
                "add_collection_view",
                json!({ "collectionPath": collection, "view": { "type": "table", "name": "Other" } }),
            ),
            (
                "update_collection_view",
                json!({ "collectionPath": collection, "viewName": "Other", "patch": { "name": "Grid" } }),
            ),
            (
                "delete_collection_view",
                json!({ "collectionPath": collection, "viewName": "Grid" }),
            ),
            (
                "delete_collection_column",
                json!({ "collectionPath": collection, "columnName": "Extra", "deleteValues": true }),
            ),
        ]
    };
    let before = source_snapshot(project);

    for (name, args) in calls("child/board") {
        let result = call_tool(&host, Some(&target), name, args.clone()).await;
        assert_eq!(error_code(&result), "PATH_IN_OTHER_SPACE", "{name} {args}");
        let message = format!("{result:?}");
        assert!(message.contains("Space child"), "{name}: {message}");
    }
    let after = source_snapshot(project);
    let changed: Vec<_> = after
        .iter()
        .filter(|entry| !before.contains(entry))
        .chain(before.iter().filter(|entry| !after.contains(entry)))
        .map(|(path, _)| path.clone())
        // The repository write lock is a local runtime file, not content.
        .filter(|path| !path.ends_with(".svode/write.lock"))
        .collect();
    assert!(changed.is_empty(), "{changed:?}");

    // The same schema changes through the child Space apply.
    for (name, mut args) in calls("board") {
        args["spaceId"] = json!("child");
        let result = call_tool(&host, Some(&target), name, args.clone()).await;
        assert!(!result.is_error, "{name}: {:?}", result.structured_content);
    }
    let schema = fs::read_to_string(project.join("child/board/schema.yaml")).unwrap();
    assert!(schema.contains("color: red"), "{schema}");
    assert!(
        !schema.contains("Extra") && !schema.contains("Grid"),
        "{schema}"
    );
}

/// A relation of a root Collection to a Collection of the registered child
/// Space without `relation_scope` is refused with PATH_IN_OTHER_SPACE and a
/// `relation_scope` hint before any write; through `relation_scope` the
/// two-way relation applies with its reverse column in the child Space.
#[tokio::test]
async fn a_relation_without_scope_to_a_child_space_collection_is_refused() {
    let fixture = structure_fixture();
    let project = &fixture.project;
    write(
        &project.join("child/board/schema.yaml"),
        "columns: []\nviews: []\n",
    );
    write(
        &project.join("child/board/README.md"),
        "---\ntitle: Board\n---\n",
    );
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);
    let before = source_snapshot(project);

    for (name, args) in [
        (
            "add_collection_column",
            json!({
                "collectionPath": "tasks",
                "column": { "name": "Card", "type": "relation", "relation": "child/board", "two_way": "Tasks" }
            }),
        ),
        (
            "update_collection_column",
            json!({ "collectionPath": "tasks", "columnName": "Sprint", "patch": { "relation": "child/board" } }),
        ),
    ] {
        let result = call_tool(&host, Some(&target), name, args.clone()).await;
        assert_eq!(error_code(&result), "PATH_IN_OTHER_SPACE", "{name} {args}");
        let message = format!("{result:?}");
        assert!(
            message.contains("Space child") && message.contains("relation_scope"),
            "{name}: {message}"
        );
    }
    let after = source_snapshot(project);
    let changed: Vec<_> = after
        .iter()
        .filter(|entry| !before.contains(entry))
        .chain(before.iter().filter(|entry| !after.contains(entry)))
        .map(|(path, _)| path.clone())
        // The repository write lock is a local runtime file, not content.
        .filter(|path| !path.ends_with(".svode/write.lock"))
        .collect();
    assert!(changed.is_empty(), "{changed:?}");

    let result = call_tool(
        &host,
        Some(&target),
        "add_collection_column",
        json!({
            "collectionPath": "tasks",
            "column": {
                "name": "Card",
                "type": "relation",
                "relation": "board",
                "relation_scope": { "type": "space", "id": "child" },
                "two_way": "Tasks"
            }
        }),
    )
    .await;
    assert!(!result.is_error, "{:?}", result.structured_content);
    let board = fs::read_to_string(project.join("child/board/schema.yaml")).unwrap();
    assert!(
        board.contains("name: Tasks") && board.contains("relation_scope: root"),
        "{board}"
    );
}

#[tokio::test]
async fn structural_actions_in_a_submodule_space_need_the_parent_gitlink_repository() {
    let fixture = structure_fixture();
    let project = &fixture.project;
    let child = project.join("child");
    write(&child.join("notes/page.md"), "---\ntitle: Page\n---\n");
    git(&child, &["init", "-q"]);
    write(
        &project.join(".gitmodules"),
        "[submodule \"child\"]\n\tpath = child\n\turl = https://example.invalid/child.git\n",
    );
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    *host.denied_repositories.lock().unwrap() = vec![project.clone()];
    let target = root_target(&fixture);
    let before = source_snapshot(project);
    let actions = [
        (
            "rename_content",
            json!({ "spaceId": "child", "from": "notes", "to": "ideas" }),
        ),
        (
            "move_content",
            json!({ "spaceId": "child", "from": "notes/page.md", "toParent": "" }),
        ),
    ];

    for (name, args) in &actions {
        let result = call_tool(&host, Some(&target), name, args.clone()).await;
        assert_eq!(error_code(&result), "REPOSITORY_ACCESS_DENIED", "{name}");
    }

    assert_eq!(source_snapshot(project), before);
    assert!(host.authorized().contains(project));

    host.denied_repositories.lock().unwrap().clear();
    let (name, args) = &actions[0];
    let renamed = call_tool(&host, Some(&target), name, args.clone()).await;
    assert!(!renamed.is_error, "{:?}", renamed.structured_content);
    assert!(child.join("ideas/page.md").is_file());
}

#[tokio::test]
async fn managed_import_uses_the_shared_plan_and_host_delivery() {
    let fixture = write_fixture();
    let target = root_target(&fixture);
    let photo = fixture.project.parent().unwrap().join("photo.png");
    fs::write(&photo, b"image").unwrap();
    write(
        &fixture.project.join(".svode/config.json"),
        &json!({
            "name": "Project",
            "assets": { "strategy": "in-git" },
            "spaces": [{ "id": "child", "path": "child", "repo": null }]
        })
        .to_string(),
    );
    let host = FixtureHost::new(None);

    let imported = call_tool(
        &host,
        Some(&target),
        "import_asset",
        json!({ "contentPath": "leaf.md", "sourcePath": photo.to_string_lossy() }),
    )
    .await;
    let imported = structured(&imported);
    assert_eq!(imported["contentPath"], "leaf/README.md");
    assert_eq!(imported["fileName"], "photo.png");
    let attachment = imported["attachmentPath"].as_str().unwrap();
    assert!(fixture.project.join(attachment).is_file());
    assert!(!changed(imported).is_empty());
    let deliveries = host.deliveries.lock().unwrap().clone();
    assert_eq!(deliveries.len(), 1);
    assert!(deliveries[0].converted_page);
    assert_eq!(deliveries[0].canonical_content_path, "leaf/README.md");

    // Without spaceId the frozen default child Space owns the import, not
    // the root Space with a README at the same relative path.
    host.index
        .upsert_space(
            &fixture.project,
            "child",
            "child",
            SpaceStatus::Ready,
            Some("Child".to_string()),
        )
        .await;
    let child = call_tool(
        &host,
        Some(&child_target(&fixture)),
        "import_asset",
        json!({ "contentPath": "README.md", "sourcePath": photo.to_string_lossy() }),
    )
    .await;
    let child = structured(&child);
    assert_eq!(child["spaceId"], "child");
    assert_eq!(child["contentPath"], "README.md");
    let attachment = child["attachmentPath"].as_str().unwrap();
    assert!(fixture.project.join("child").join(attachment).is_file());
    assert!(!fixture.project.join(attachment).exists());

    let escaped = call_tool(
        &host,
        Some(&target),
        "import_asset",
        json!({ "contentPath": ".git/config.md", "sourcePath": photo.to_string_lossy() }),
    )
    .await;
    assert_eq!(error_code(&escaped), "PATH_FORBIDDEN");
    let legacy = call_tool(
        &host,
        Some(&target),
        "import_asset",
        json!({ "contentPath": "links.md", "sourcePath": photo.to_string_lossy(), "path": "x" }),
    )
    .await;
    assert_eq!(error_code(&legacy), "SERIALIZATION_ERROR");

    write(
        &fixture.project.join(".svode/config.json"),
        &json!({
            "name": "Project",
            "assets": {
                "strategy": "lfs-remote",
                "binaryRouting": { "version": 1, "lfsExtensions": ["png"] }
            }
        })
        .to_string(),
    );
    let not_ready = FixtureHost {
        lfs_ready: Some(false),
        ..FixtureHost::new(None)
    };
    let refused = call_tool(
        &not_ready,
        Some(&target),
        "import_asset",
        json!({ "contentPath": "README.md", "sourcePath": photo.to_string_lossy() }),
    )
    .await;
    assert_eq!(error_code(&refused), "LFS_TOOLING_UNAVAILABLE");
    assert!(
        refused.content[0]
            .text
            .contains("Git LFS route is not ready: git-lfs is not installed")
    );
    assert!(
        refused.structured_content.as_ref().unwrap()["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("install git-lfs")
    );
    assert_eq!(not_ready.lfs_probes.lock().unwrap().len(), 1);
    assert!(!fixture.project.join("photo.png").exists());
    assert!(not_ready.deliveries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn import_asset_refuses_an_unknown_storage_strategy_before_writing() {
    let fixture = write_fixture();
    let target = root_target(&fixture);
    let photo = fixture.project.parent().unwrap().join("photo.png");
    fs::write(&photo, b"image").unwrap();
    write(
        &fixture.project.join(".svode/config.json"),
        &json!({ "name": "Project", "assets": { "strategy": "lfs-future" } }).to_string(),
    );
    let host = FixtureHost::new(None);

    let refused = call_tool(
        &host,
        Some(&target),
        "import_asset",
        json!({ "contentPath": "README.md", "sourcePath": photo.to_string_lossy() }),
    )
    .await;

    assert!(refused.is_error);
    assert!(
        refused.content[0]
            .text
            .contains("`lfs-future` was set by a newer Svode version")
    );
    assert!(!fixture.project.join("photo.png").exists());
    assert!(host.deliveries.lock().unwrap().is_empty());
}

const ROUTINE_TOOLS: [&str; 6] = [
    "list_routines",
    "get_routine",
    "create_routine",
    "update_routine",
    "delete_routine",
    "run_routine",
];

fn review_routine(name: &str, enabled: bool) -> Value {
    json!({
        "name": name,
        "enabled": enabled,
        "trigger": { "type": "event", "event": "collection.entry_created" },
        "action": {
            "type": "update_properties",
            "target": "trigger.entry",
            "set": { "reviewed": true }
        },
        "body": "Managed by Svode."
    })
}

fn routine_caller() -> RoutineCaller {
    RoutineCaller::Launch {
        routine_run_id: "run-one".to_string(),
        launch_id: "launch-one".to_string(),
    }
}

fn routine_files(fixture: &Fixture) -> Vec<String> {
    let dir = fixture.project.join("tasks/.routines");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[tokio::test]
async fn routine_definitions_use_the_shared_owner_with_strict_candidate_cas_and_policy() {
    let fixture = structure_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);

    let empty = call(
        "list_routines",
        json!({ "spaceId": "root", "collectionPath": "tasks" }),
    )
    .await;
    assert_eq!(structured(&empty)["total"], 0);
    assert_eq!(structured(&empty)["automaticAuthorityEnabled"], false);
    assert_eq!(structured(&empty)["owner"]["ownerPath"], "tasks");

    let unknown_executor = call(
        "create_routine",
        json!({
            "spaceId": "root",
            "collectionPath": "tasks",
            "definition": {
                "name": "Agent task",
                "trigger": { "type": "manual" },
                "action": { "type": "run_agent", "executor": "agent:01arz3ndektsv4rrffq69g5fav" },
                "body": "Do it."
            }
        }),
    )
    .await;
    assert_eq!(error_code(&unknown_executor), "ROUTINE_INVALID");
    let unconfirmed = call(
        "create_routine",
        json!({
            "spaceId": "root",
            "collectionPath": "tasks",
            "definition": review_routine("Keep review state", true)
        }),
    )
    .await;
    assert_eq!(
        error_code(&unconfirmed),
        "ROUTINE_AUTOMATIC_CONFIRMATION_REQUIRED"
    );
    let routine_target = RequestTarget {
        routine_caller: Some(routine_caller()),
        ..root_target(&fixture)
    };
    let recursive = call_tool(
        &host,
        Some(&routine_target),
        "create_routine",
        json!({
            "spaceId": "root",
            "collectionPath": "tasks",
            "definition": review_routine("Keep review state", true),
            "confirmAutomaticExecution": true
        }),
    )
    .await;
    assert_eq!(error_code(&recursive), "ROUTINE_RECURSION_GUARD");
    assert!(routine_files(&fixture).is_empty());
    assert!(host.authorized().is_empty());
    assert!(host.routine_invalidations.lock().unwrap().is_empty());

    let created = call(
        "create_routine",
        json!({
            "spaceId": "root",
            "collectionPath": "tasks",
            "definition": review_routine("Keep review state", false)
        }),
    )
    .await;
    let created = structured(&created).clone();
    assert_eq!(created["path"], "tasks/.routines/Keep review state.md");
    assert_eq!(
        created["changedPaths"],
        json!(["tasks/.routines/Keep review state.md"])
    );
    assert_eq!(created["detail"]["valid"], true);
    assert_eq!(created["detail"]["definition"]["body"], "Managed by Svode.");
    assert_eq!(host.authorized(), vec![fixture.project.clone()]);
    assert_eq!(
        host.routine_invalidations.lock().unwrap()[0].owner_path,
        "tasks"
    );
    let routine_id = created["routineId"].as_str().unwrap().to_string();
    let fingerprint = created["fingerprint"].as_str().unwrap().to_string();

    let duplicate = call(
        "create_routine",
        json!({
            "spaceId": "root",
            "collectionPath": "tasks",
            "definition": review_routine("Keep review state", false)
        }),
    )
    .await;
    assert_eq!(error_code(&duplicate), "ROUTINE_NAME_CONFLICT");

    let detail = call(
        "get_routine",
        json!({ "spaceId": "root", "collectionPath": "tasks", "routineId": routine_id }),
    )
    .await;
    assert_eq!(structured(&detail)["fingerprint"], fingerprint.as_str());
    let listed = call(
        "list_routines",
        json!({ "spaceId": "root", "collectionPath": "tasks" }),
    )
    .await;
    assert_eq!(structured(&listed)["total"], 1);
    assert!(
        structured(&listed)["routines"][0]
            .get("definition")
            .is_none()
    );

    let source = read(&fixture, "tasks/.routines/Keep review state.md");
    let stale = call(
        "update_routine",
        json!({
            "spaceId": "root",
            "collectionPath": "tasks",
            "routineId": routine_id,
            "expectedFingerprint": "stale",
            "definition": review_routine("Review state", false)
        }),
    )
    .await;
    assert_eq!(error_code(&stale), "ROUTINE_FINGERPRINT_CONFLICT");
    assert_eq!(
        stale.structured_content.as_ref().unwrap()["error"]["currentFingerprint"],
        fingerprint.as_str()
    );
    let invalid = call(
        "update_routine",
        json!({
            "spaceId": "root",
            "collectionPath": "tasks",
            "routineId": routine_id,
            "expectedFingerprint": fingerprint,
            "definition": {
                "name": "Keep review state",
                "trigger": { "type": "manual" },
                "action": { "type": "run_agent", "executor": "agent:01arz3ndektsv4rrffq69g5fav" },
                "body": ""
            }
        }),
    )
    .await;
    assert_eq!(error_code(&invalid), "ROUTINE_INVALID");
    assert_eq!(
        read(&fixture, "tasks/.routines/Keep review state.md"),
        source
    );

    let updated = call(
        "update_routine",
        json!({
            "spaceId": "root",
            "collectionPath": "tasks",
            "routineId": routine_id,
            "expectedFingerprint": fingerprint,
            "definition": review_routine("Review state", false)
        }),
    )
    .await;
    let updated = structured(&updated).clone();
    assert_eq!(
        updated["changedPaths"],
        json!([
            "tasks/.routines/Keep review state.md",
            "tasks/.routines/Review state.md"
        ])
    );
    assert_eq!(routine_files(&fixture), vec!["Review state.md".to_string()]);

    let deleted = call(
        "delete_routine",
        json!({
            "spaceId": "root",
            "collectionPath": "tasks",
            "routineId": routine_id,
            "expectedFingerprint": updated["fingerprint"]
        }),
    )
    .await;
    assert_eq!(
        structured(&deleted)["path"],
        "tasks/.routines/Review state.md"
    );
    assert!(routine_files(&fixture).is_empty());
    assert_eq!(host.routine_invalidations.lock().unwrap().len(), 3);
    assert_eq!(commit_count(&fixture), "1");

    for (args, code) in [
        (json!({ "spaceId": " root" }), "INVALID_SPACE_ID"),
        (
            json!({ "spaceId": "root", "collectionPath": "tasks/.routines" }),
            "PATH_FORBIDDEN",
        ),
        (
            json!({ "spaceId": "root", "collectionPath": "../tasks" }),
            "INVALID_PATH",
        ),
    ] {
        assert_eq!(error_code(&call("list_routines", args).await), code);
    }
}

#[tokio::test]
async fn run_routine_goes_through_the_host_runner_and_is_blocked_for_routine_callers() {
    let fixture = structure_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let run_args = json!({
        "spaceId": "root",
        "collectionPath": "tasks",
        "routineId": "routine:one",
        "expectedFingerprint": "fingerprint-one"
    });

    let started = call_tool(&host, Some(&target), "run_routine", run_args.clone()).await;
    assert_eq!(structured(&started)["status"], "started");
    assert_eq!(structured(&started)["routineRunId"], "run-fixture");
    assert_eq!(
        host.runs(),
        vec![(
            "tasks".to_string(),
            "routine:one".to_string(),
            "fingerprint-one".to_string()
        )]
    );
    assert_eq!(host.authorized(), vec![fixture.project.clone()]);

    let routine_target = RequestTarget {
        routine_caller: Some(routine_caller()),
        ..root_target(&fixture)
    };
    let recursive = call_tool(
        &host,
        Some(&routine_target),
        "run_routine",
        run_args.clone(),
    )
    .await;
    assert_eq!(structured(&recursive)["status"], "blocked");
    assert_eq!(structured(&recursive)["code"], "ROUTINE_RECURSION_GUARD");
    assert_eq!(host.runs().len(), 1);

    let denied = FixtureHost::denying_mutations();
    let denied_run = call_tool(&denied, Some(&target), "run_routine", run_args.clone()).await;
    assert_eq!(error_code(&denied_run), "REPOSITORY_ACCESS_DENIED");
    assert!(denied.runs().is_empty());
    for (tool, args) in [
        (
            "create_routine",
            json!({
                "spaceId": "root",
                "collectionPath": "tasks",
                "definition": review_routine("Keep review state", false)
            }),
        ),
        (
            "delete_routine",
            json!({
                "spaceId": "root",
                "collectionPath": "tasks",
                "routineId": "routine:one",
                "expectedFingerprint": "fingerprint-one"
            }),
        ),
    ] {
        let result = call_tool(&denied, Some(&target), tool, args).await;
        assert_eq!(error_code(&result), "REPOSITORY_ACCESS_DENIED", "{tool}");
    }
    assert!(routine_files(&fixture).is_empty());

    let without_runner = FixtureHost::without_runner();
    let names = served_names(&without_runner);
    assert_eq!(names.len(), 58);
    assert!(!names.contains(&"run_routine".to_string()));
    assert_eq!(
        error_code(&call_tool(&without_runner, Some(&target), "run_routine", run_args).await),
        "UNKNOWN_TOOL"
    );

    let limited = FixtureHost::serving(&FIRST_SLICE_TOOLS);
    for name in ROUTINE_TOOLS {
        let result = call_tool(&limited, Some(&target), name, json!({})).await;
        assert_eq!(error_code(&result), "UNKNOWN_TOOL", "{name}");
    }
}

/// Proof of the seam over the whole catalog: every tool the host publishes
/// is dispatched by the library on a host without Tauri; none falls through
/// to a host-owned handler. App process tools need an App process runtime
/// this host does not have; `app_process_dispatch` covers them.
#[tokio::test]
async fn every_catalog_tool_is_dispatched_by_the_library() {
    let fixture = fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let names = served_definitions(&host)
        .into_iter()
        .map(|definition| definition.name)
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 59);
    for name in names {
        let result = call_tool(&host, Some(&target), name, json!({})).await;
        if result.is_error {
            assert_ne!(error_code(&result), "UNKNOWN_TOOL", "{name}");
        }
    }
}

/// A host that reports only the pools its runtime keeps open (the default
/// seam) answers an index-backed read without an open pool with
/// `INDEX_UNAVAILABLE`, never an empty result, and creates no index.
#[tokio::test]
async fn index_backed_reads_without_an_open_index_are_unavailable() {
    let fixture = index_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    for (name, arguments) in [
        ("search_pages", json!({ "query": "Needle" })),
        (
            "query_collection_items",
            json!({ "collectionPath": "tasks" }),
        ),
        ("get_knowledge_status", json!({})),
        (
            "search_knowledge",
            json!({ "query": "Needle", "scope": "project" }),
        ),
        ("get_related_context", json!({ "query": "Needle" })),
    ] {
        let result = call_tool(&host, Some(&target), name, arguments).await;
        assert_eq!(error_code(&result), "INDEX_UNAVAILABLE", "{name}");
        let error = &result.structured_content.as_ref().unwrap()["error"];
        assert_eq!(
            error["diagnostics"][0]["code"], "pool_unavailable",
            "{name}"
        );
    }
    assert!(!fixture.project.join(".svode/index.db").exists());
    assert!(!fixture.project.join("child/.svode/index.db").exists());
}

/// The same host reports the state of an open index in `index`: fresh
/// without a completed check of this process until its reconciliation
/// cycle runs.
#[tokio::test]
async fn index_backed_reads_report_the_open_index_of_the_host() {
    let fixture = index_fixture();
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);
    let search = call_tool(
        &host,
        Some(&target),
        "search_pages",
        json!({ "query": "Needle" }),
    )
    .await;
    let index = &structured(&search)["index"];
    assert_eq!(index["status"], "fresh");
    assert_eq!(index["verifiedAt"], Value::Null);

    let root = IndexKey::Root(fixture.project.clone());
    host.updates
        .reconcile_space(&host.index, &root, None::<&GitCli>)
        .await
        .unwrap();
    for (name, arguments) in [
        ("search_pages", json!({ "query": "Needle" })),
        (
            "query_collection_items",
            json!({ "collectionPath": "tasks" }),
        ),
        ("get_knowledge_status", json!({})),
    ] {
        let result = call_tool(&host, Some(&target), name, arguments).await;
        let index = &structured(&result)["index"];
        assert_eq!(index["status"], "fresh", "{name}");
        assert!(index["verifiedAt"].is_string(), "{name}");
    }
    host.routines.close_key(&root).await;
}

const ROOT_REVIEWER: &str = "01arz3ndektsv4rrffq69g5fav";
const ROOT_WRITER: &str = "01arz3ndektsv4rrffq69g5faw";
const CHILD_RESEARCHER: &str = "01arz3ndektsv4rrffq69g5fax";
const SIBLING_EDITOR: &str = "01arz3ndektsv4rrffq69g5fay";

fn write_agent_catalog(owner: &Path, actors: &[(&str, &str)]) {
    let actors = actors
        .iter()
        .map(|(id, name)| {
            json!({
                "id": id,
                "name": name,
                "description": format!("{name} agent"),
                "adapters": [
                    { "adapter": "codex", "model": "gpt-5.5", "effort": "high" },
                    { "adapter": "claude-code" }
                ]
            })
        })
        .collect::<Vec<_>>();
    write(
        &owner.join(".svode/agent-actors.json"),
        &json!({ "schemaVersion": 1, "actors": actors }).to_string(),
    );
}

/// Root with two agents, a child with its own agent and a Collection, and a
/// sibling child with its own agent.
fn agent_actors_fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project").canonicalize_or_create();
    write(
        &project.join(".svode/config.json"),
        &json!({
            "name": "Project",
            "spaces": [
                { "id": "child", "path": "child", "repo": null },
                { "id": "sibling", "path": "sibling", "repo": null }
            ]
        })
        .to_string(),
    );
    for (path, source) in [
        ("README.md", "---\ntitle: Project\n---\n"),
        ("child/README.md", "---\ntitle: Child\n---\n"),
        ("child/tasks/README.md", "---\ntitle: Tasks\n---\n"),
        ("child/tasks/schema.yaml", "columns: []\nviews: []\n"),
        ("sibling/README.md", "---\ntitle: Sibling\n---\n"),
    ] {
        write(&project.join(path), source);
    }
    for space in ["child", "sibling"] {
        write(
            &project.join(space).join(".svode/config.json"),
            &json!({ "name": space }).to_string(),
        );
    }
    // Root is a V2 catalog with a device mode in its local overlay; the
    // child and the sibling are V1 catalogs read as V2.
    write(
        &project.join(".svode/agent-actors.json"),
        &json!({
            "schemaVersion": 2,
            "actors": [
                {
                    "id": ROOT_REVIEWER,
                    "name": "Reviewer",
                    "description": "Reviewer agent",
                    "binding": {
                        "agent": "claude-code",
                        "settings": [{ "setting": "model", "value": "opus" }]
                    }
                },
                {
                    "id": ROOT_WRITER,
                    "name": "Writer",
                    "description": "Writer agent",
                    "binding": { "participant": true }
                }
            ]
        })
        .to_string(),
    );
    write(
        &project.join(".svode/local.json"),
        &json!({
            "agentActorsLocalVersion": 2,
            "agentActors": {
                ROOT_REVIEWER: { "mode": { "agent": "claude-code", "setting": "mode", "value": "plan" } }
            }
        })
        .to_string(),
    );
    write_agent_catalog(&project.join("child"), &[(CHILD_RESEARCHER, "Researcher")]);
    write_agent_catalog(&project.join("sibling"), &[(SIBLING_EDITOR, "Editor")]);
    git(&project, &["init", "-q"]);
    git(&project, &["config", "user.email", "agent@example.com"]);
    git(&project, &["config", "user.name", "Agent"]);
    git(&project, &["config", "maintenance.auto", "false"]);
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "fixture"]);
    Fixture {
        _temp: temp,
        project,
    }
}

fn agent_routine(name: &str, reference: &str) -> Value {
    json!({
        "name": name,
        "trigger": { "type": "manual" },
        "action": { "type": "run_agent", "executor": reference },
        "body": "Do it."
    })
}

fn references(result: &Value) -> Vec<(String, String)> {
    result["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| {
            (
                agent["reference"].as_str().unwrap().to_string(),
                agent["ownerSpaceId"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn agent_ref(id: &str) -> String {
    format!("agent:{id}")
}

/// Asserts that `value` has exactly the shape `schema` publishes: every
/// required field, no field outside a closed object, and the declared
/// JSON types down to array items.
fn assert_matches_schema(value: &Value, schema: &Value, at: &str) {
    if let Some(types) = schema.get("type") {
        let types = match types {
            Value::String(name) => vec![name.as_str()],
            Value::Array(names) => names.iter().map(|name| name.as_str().unwrap()).collect(),
            _ => panic!("{at}: type"),
        };
        let actual = match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        assert!(types.contains(&actual), "{at}: {actual} is not {types:?}");
    }
    if let (Some(object), Some(properties)) = (value.as_object(), schema.get("properties")) {
        for required in schema["required"].as_array().unwrap() {
            assert!(
                object.contains_key(required.as_str().unwrap()),
                "{at}: {required}"
            );
        }
        for (key, field) in object {
            let property = properties
                .get(key)
                .unwrap_or_else(|| panic!("{at}: unpublished field {key}"));
            assert_matches_schema(field, property, &format!("{at}.{key}"));
        }
    }
    if let Some(expected) = schema.get("const") {
        assert_eq!(value, expected, "{at}: const");
    }
    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        // The published unions are tagged by `kind`.
        let branch = branches
            .iter()
            .find(|branch| branch["properties"]["kind"]["const"] == value["kind"])
            .unwrap_or_else(|| panic!("{at}: no oneOf branch for {value}"));
        assert_matches_schema(value, branch, at);
    }
    if let (Some(items), Some(schema)) = (value.as_array(), schema.get("items")) {
        for (index, item) in items.iter().enumerate() {
            assert_matches_schema(item, schema, &format!("{at}[{index}]"));
        }
    }
}

fn agent_actors_output_schema() -> Value {
    catalog::definitions()
        .into_iter()
        .find(|definition| definition.name == "list_agent_actors")
        .unwrap()
        .output_schema
        .unwrap()
}

#[tokio::test]
async fn agent_actors_are_the_executor_domain_of_a_space_and_its_collections() {
    let fixture = agent_actors_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);

    let child = call("list_agent_actors", json!({ "spaceId": "child" })).await;
    let child = structured(&child).clone();
    assert_matches_schema(&child, &agent_actors_output_schema(), "child");
    assert_eq!(child["spaceId"], "child");
    assert_eq!(
        references(&child),
        [
            (agent_ref(CHILD_RESEARCHER), "child".to_string()),
            (agent_ref(ROOT_REVIEWER), "root".to_string()),
            (agent_ref(ROOT_WRITER), "root".to_string()),
        ]
    );
    assert_eq!(child["diagnostics"], json!([]));
    assert_eq!(
        child["agents"][0],
        json!({
            "reference": agent_ref(CHILD_RESEARCHER),
            "name": "Researcher",
            "description": "Researcher agent",
            "ownerSpaceId": "child",
            "binding": {
                "kind": "agent",
                "agent": "codex",
                "settings": [
                    { "setting": "model", "value": "gpt-5.5" },
                    { "setting": "reasoning_effort", "value": "high" }
                ]
            }
        })
    );
    let root = call("list_agent_actors", json!({ "spaceId": "root" })).await;
    let root = structured(&root).clone();
    assert_matches_schema(&root, &agent_actors_output_schema(), "root");
    assert_eq!(
        references(&root),
        [
            (agent_ref(ROOT_REVIEWER), "root".to_string()),
            (agent_ref(ROOT_WRITER), "root".to_string()),
        ]
    );
    assert_eq!(
        root["agents"][0]["binding"],
        json!({
            "kind": "agent",
            "agent": "claude-code",
            "settings": [{ "setting": "model", "value": "opus" }]
        })
    );
    assert_eq!(
        root["agents"][1]["binding"],
        json!({ "kind": "participant" })
    );
    // The device mode, the default agent and device paths stay local.
    let text = root.to_string();
    for local in [
        "plan",
        "\"mode\"",
        "approval",
        "defaultAgent",
        fixture.project.to_str().unwrap(),
    ] {
        assert!(!text.contains(local), "{local}");
    }

    // Every listed reference is accepted by the Space owner and by its
    // Collection; the agent of a sibling is refused without a write.
    for (index, (reference, _)) in references(&child).into_iter().enumerate() {
        for collection in [None, Some("tasks")] {
            let created = call(
                "create_routine",
                json!({
                    "spaceId": "child",
                    "collectionPath": collection,
                    "definition": agent_routine(&format!("Run {index}"), &reference)
                }),
            )
            .await;
            assert_eq!(structured(&created)["detail"]["valid"], true, "{reference}");
        }
    }
    for collection in [None, Some("tasks")] {
        let refused = call(
            "create_routine",
            json!({
                "spaceId": "child",
                "collectionPath": collection,
                "definition": agent_routine("Sibling", &agent_ref(SIBLING_EDITOR))
            }),
        )
        .await;
        assert_eq!(error_code(&refused), "ROUTINE_INVALID");
        assert!(
            refused.structured_content.as_ref().unwrap()["error"]["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["code"] == "routine_executor_unavailable")
        );
    }
    let child_space = fixture.project.join("child");
    assert!(!child_space.join(".routines/Sibling.md").exists());
    assert!(!child_space.join("tasks/.routines/Sibling.md").exists());

    // A child opened as its own project inherits no root catalog.
    let standalone = RequestTarget {
        project_path: child_space.to_string_lossy().to_string(),
        default_space_id: None,
        default_space_path: child_space.to_string_lossy().to_string(),
        routine_caller: None,
    };
    let own = call_tool(
        &host,
        Some(&standalone),
        "list_agent_actors",
        json!({ "spaceId": "root" }),
    )
    .await;
    assert_eq!(
        references(structured(&own)),
        [(agent_ref(CHILD_RESEARCHER), "root".to_string())]
    );
    let inherited = call_tool(
        &host,
        Some(&standalone),
        "create_routine",
        json!({
            "spaceId": "root",
            "definition": agent_routine("Inherited", &agent_ref(ROOT_REVIEWER))
        }),
    )
    .await;
    assert_eq!(error_code(&inherited), "ROUTINE_INVALID");
    host.routines.close_project(&fixture.project).await;
    host.routines.close_project(&child_space).await;
}

#[tokio::test]
async fn agent_actor_diagnostics_keep_readable_agents_and_name_no_device_path() {
    let fixture = agent_actors_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);
    let child_space = fixture.project.join("child");
    let project_path = fixture.project.to_string_lossy().to_string();

    // An unreadable own catalog keeps the agents of root.
    write(&child_space.join(".svode/agent-actors.json"), "{ not json");
    let unreadable = call("list_agent_actors", json!({ "spaceId": "child" })).await;
    let unreadable = structured(&unreadable).clone();
    assert_matches_schema(&unreadable, &agent_actors_output_schema(), "unreadable");
    assert_eq!(
        references(&unreadable),
        [
            (agent_ref(ROOT_REVIEWER), "root".to_string()),
            (agent_ref(ROOT_WRITER), "root".to_string()),
        ]
    );
    let [diagnostic] = unreadable["diagnostics"].as_array().unwrap().as_slice() else {
        panic!("one diagnostic: {unreadable}");
    };
    assert_eq!(diagnostic["code"], "catalog_unavailable");
    assert_eq!(diagnostic["ownerSpaceId"], "child");
    assert_eq!(diagnostic["reference"], Value::Null);
    // The wire keeps its fields; the message reads as a phrase.
    let mut fields = diagnostic
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    fields.sort();
    assert_eq!(fields, ["code", "message", "ownerSpaceId", "reference"]);
    let message = diagnostic["message"].as_str().unwrap();
    assert!(message.starts_with("Invalid agent catalog: "), "{message}");
    assert!(!unreadable.to_string().contains(&project_path));

    // An id of both the own and the root catalog is left out and refused.
    write_agent_catalog(
        &child_space,
        &[(CHILD_RESEARCHER, "Researcher"), (ROOT_REVIEWER, "Shadow")],
    );
    let ambiguous = call("list_agent_actors", json!({ "spaceId": "child" })).await;
    let ambiguous = structured(&ambiguous).clone();
    assert_matches_schema(&ambiguous, &agent_actors_output_schema(), "ambiguous");
    assert_eq!(
        references(&ambiguous),
        [
            (agent_ref(CHILD_RESEARCHER), "child".to_string()),
            (agent_ref(ROOT_WRITER), "root".to_string()),
        ]
    );
    let diagnostics = ambiguous["diagnostics"].as_array().unwrap();
    assert_eq!(
        diagnostics
            .iter()
            .map(|diagnostic| (
                diagnostic["code"].as_str().unwrap(),
                diagnostic["ownerSpaceId"].as_str().unwrap(),
                diagnostic["reference"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [
            (
                "ambiguous_actor_id",
                "child",
                agent_ref(ROOT_REVIEWER).as_str()
            ),
            (
                "ambiguous_actor_id",
                "root",
                agent_ref(ROOT_REVIEWER).as_str()
            ),
        ]
    );
    assert!(!ambiguous.to_string().contains(&project_path));
    let refused = call(
        "create_routine",
        json!({
            "spaceId": "child",
            "definition": agent_routine("Shadowed", &agent_ref(ROOT_REVIEWER))
        }),
    )
    .await;
    assert_eq!(error_code(&refused), "ROUTINE_INVALID");
    assert!(!child_space.join(".routines/Shadowed.md").exists());

    // Missing catalogs are empty contributions without diagnostics.
    for owner in [&fixture.project, &child_space] {
        fs::remove_file(owner.join(".svode/agent-actors.json")).unwrap();
    }
    let empty = call("list_agent_actors", json!({ "spaceId": "child" })).await;
    assert_eq!(
        structured(&empty),
        &json!({ "spaceId": "child", "agents": [], "diagnostics": [] })
    );

    // The Space is addressed exactly like a Routine owner.
    for space_id in ["", " child", "child "] {
        let invalid = call("list_agent_actors", json!({ "spaceId": space_id })).await;
        assert_eq!(error_code(&invalid), "INVALID_SPACE_ID", "{space_id:?}");
    }
    let missing = call("list_agent_actors", json!({})).await;
    assert_eq!(error_code(&missing), "SERIALIZATION_ERROR");
    let unknown = call("list_agent_actors", json!({ "spaceId": "nowhere" })).await;
    let routines = call("list_routines", json!({ "spaceId": "nowhere" })).await;
    assert_eq!(error_code(&unknown), error_code(&routines));
}

#[tokio::test]
async fn deep_pages_of_a_collection_take_page_tools_unless_nested_items_is_set() {
    let fixture = write_fixture();
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);
    let root = fixture.project.as_path();
    write(
        &root.join("tasks/b/README.md"),
        "---\ntitle: B\nStatus: Todo\n---\n",
    );
    write(
        &root.join("tasks/b/note.md"),
        "---\ntitle: Note\n---\nNote body\n",
    );

    let schema = call(
        "get_collection_schema",
        json!({ "collectionPath": "tasks" }),
    )
    .await;
    assert!(structured(&schema)["schema"].get("nested_items").is_none());

    let page = call("read_page", json!({ "path": "tasks/b/note.md" })).await;
    assert_eq!(structured(&page)["page"]["body"], "Note body\n");
    let written = call(
        "write_page",
        json!({
            "path": "tasks/b/note.md",
            "content": "Edited\n",
            "sourceVersion": version(root, "tasks/b/note.md")
        }),
    )
    .await;
    assert_eq!(changed(structured(&written)), ["tasks/b/note.md"]);
    let item = call("read_collection_item", json!({ "path": "tasks/b/note.md" })).await;
    assert_eq!(error_code(&item), "NOT_A_COLLECTION_ITEM");

    let created = call(
        "create_page",
        json!({ "parentPath": "tasks/b", "title": "Spec" }),
    )
    .await;
    assert_eq!(structured(&created)["path"], "tasks/b/Spec.md");
    assert_eq!(read(&fixture, "tasks/b/Spec.md"), "---\ntitle: Spec\n---\n");

    let schema_path = root.join("tasks/schema.yaml");
    let flagged = format!(
        "nested_items: true\n{}",
        read(&fixture, "tasks/schema.yaml")
    );
    fs::write(&schema_path, flagged).unwrap();
    let schema = call(
        "get_collection_schema",
        json!({ "collectionPath": "tasks" }),
    )
    .await;
    assert_eq!(structured(&schema)["schema"]["nested_items"], true);
    let item = call("read_collection_item", json!({ "path": "tasks/b/note.md" })).await;
    assert_eq!(structured(&item)["item"]["body"], "Edited\n");
    let page = call("read_page", json!({ "path": "tasks/b/note.md" })).await;
    assert_eq!(error_code(&page), "NOT_A_STANDALONE_PAGE");
}

/// move_content under a Page (DF-296): a leaf Page parent becomes a folder
/// Page and the folder Page the source leaves becomes a leaf in one
/// operation reported in convertedParents; the admission covers the
/// repositories of the conversions; a parent the move cannot use is refused
/// with a stable code before any write.
#[tokio::test]
async fn move_content_under_a_page_converts_its_parents_and_refuses_unusable_parents() {
    let fixture = structure_fixture();
    let project = &fixture.project;
    fs::create_dir_all(project.join("child/.git")).unwrap();
    write(&project.join("child/links.md"), "[Leaf](../leaf.md)\n");
    write(&project.join("data.txt"), "data");
    write(&project.join("hub/image.png"), "image");
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);
    let call = async |from: &str, to_parent: &str| {
        call_tool(
            &host,
            Some(&target),
            "move_content",
            json!({ "from": from, "toParent": to_parent }),
        )
        .await
    };
    let before = source_snapshot(project);

    for (from, to_parent, code) in [
        ("notes.md", "Nope/Deep", "FILE_NOT_FOUND"),
        ("notes.md", "Missing", "FILE_NOT_FOUND"),
        ("notes.md", "data.txt", "UNSUPPORTED_MOVE_PARENT"),
        ("leaf.md", "leaf.md", "UNSUPPORTED_MOVE_PARENT"),
        ("drafts", "drafts", "UNSUPPORTED_MOVE_PARENT"),
        ("drafts", "drafts/plan.md", "UNSUPPORTED_MOVE_PARENT"),
        ("notes.md", "hub.md", "FILE_ALREADY_EXISTS"),
    ] {
        let refused = call(from, to_parent).await;
        assert_eq!(error_code(&refused), code, "{from} → {to_parent}");
        let message = refused.structured_content.as_ref().unwrap()["error"]["message"]
            .as_str()
            .unwrap()
            .to_string();
        if code == "UNSUPPORTED_MOVE_PARENT" {
            assert!(message.contains("leaf Page"), "{message}");
            assert!(message.contains("README.md"), "{message}");
        }
        assert_eq!(source_snapshot(project), before, "{from} → {to_parent}");
    }

    // The conversion of the leaf rewrites a link in the child repository:
    // its refusal refuses the whole move before the first write.
    *host.denied_repositories.lock().unwrap() = vec![project.join("child")];
    let refused = call("notes.md", "leaf.md").await;
    assert_eq!(error_code(&refused), "REPOSITORY_ACCESS_DENIED");
    assert_eq!(source_snapshot(project), before);
    host.denied_repositories.lock().unwrap().clear();
    host.authorized.lock().unwrap().clear();

    let moved = call("notes.md", "leaf.md").await;
    let moved = structured(&moved);
    assert_eq!(moved["oldPath"], "notes.md");
    assert_eq!(moved["newPath"], "leaf/notes.md");
    assert_eq!(
        moved["convertedParents"],
        json!([{ "oldPath": "leaf.md", "newPath": "leaf/README.md" }])
    );
    for path in ["leaf.md", "leaf/README.md", "leaf/notes.md", "notes.md"] {
        assert!(
            changed(moved).contains(&path.to_string()),
            "{path}: {moved}"
        );
    }
    assert!(read(&fixture, "child/links.md").contains("../leaf/README.md"));
    assert!(host.authorized().contains(&project.join("child")));

    // Through a folder README into a folder Page: the folder Page `leaf`
    // that the source leaves becomes a leaf again.
    let moved = call("leaf/notes.md", "solo/README.md").await;
    let moved = structured(&moved);
    assert_eq!(moved["newPath"], "solo/notes.md");
    assert_eq!(
        moved["convertedParents"],
        json!([{ "oldPath": "leaf/README.md", "newPath": "leaf.md" }])
    );
    assert!(changed(moved).contains(&"leaf.md".to_string()));
    assert!(!project.join("leaf").exists());

    // Out of a folder Page with only service files left: they go with it.
    let moved = call("solo/notes.md", "").await;
    let moved = structured(&moved);
    assert_eq!(
        moved["convertedParents"],
        json!([{ "oldPath": "solo/README.md", "newPath": "solo.md" }])
    );
    for path in [
        "solo.md",
        "solo/README.md",
        "solo/.gitkeep",
        "solo/.DS_Store",
    ] {
        assert!(
            changed(moved).contains(&path.to_string()),
            "{path}: {moved}"
        );
    }

    // A move without a conversion reports none.
    let plain = call("notes.md", "archive").await;
    assert_eq!(structured(&plain)["convertedParents"], json!([]));
}

/// move_content tells the host when a move of a Space starts and which paths
/// it moved once it ends (DF-296): a converted target before the moved
/// content, an emptied folder Page after it. A move refused before it starts
/// tells nothing.
#[tokio::test]
async fn move_content_tells_the_host_the_paths_it_moved() {
    let fixture = structure_fixture();
    let project = &fixture.project;
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);
    let call = async |from: &str, to_parent: &str| {
        call_tool(
            &host,
            Some(&target),
            "move_content",
            json!({ "from": from, "toParent": to_parent }),
        )
        .await
    };
    let take = || std::mem::take(&mut *host.relocations.lock().unwrap());
    let space = json!(project);

    let refused = call("notes.md", "Nope/Deep").await;
    assert_eq!(error_code(&refused), "FILE_NOT_FOUND");
    assert_eq!(take(), Vec::<Value>::new());

    structured(&call("notes.md", "leaf.md").await);
    assert_eq!(
        take(),
        vec![
            json!({ "started": space }),
            json!({ "finished": space, "relocations": [
                { "from": "leaf.md", "to": "leaf/README.md", "converted": true },
                { "from": "notes.md", "to": "leaf/notes.md", "converted": false },
            ] }),
        ]
    );

    structured(&call("leaf/notes.md", "").await);
    assert_eq!(
        take(),
        vec![
            json!({ "started": space }),
            json!({ "finished": space, "relocations": [
                { "from": "leaf/notes.md", "to": "notes.md", "converted": false },
                { "from": "leaf/README.md", "to": "leaf.md", "converted": true },
            ] }),
        ]
    );
}

#[tokio::test]
async fn results_report_the_disk_spelling_of_a_path_requested_in_another_letter_case() {
    let fixture = write_fixture();
    let root = fixture.project.as_path();
    if !root.join("LEAF.md").exists() {
        // A case-sensitive file system does not find the path; the core
        // refusal is covered by its own tests.
        return;
    }
    write(&root.join("solo/README.md"), "---\ntitle: Solo\n---\n");
    write(&root.join("drafts/inner/.gitkeep"), "");
    let host = FixtureHost::new(None);
    let target = root_target(&fixture);
    let call = |name: &'static str, args: Value| call_tool(&host, Some(&target), name, args);

    let page = call(
        "write_page",
        json!({ "path": "LEAF.md", "content": "Body\n", "sourceVersion": version(root, "leaf.md") }),
    )
    .await;
    assert_eq!(page.content[0].text, "Updated Page leaf.md.");
    assert_eq!(structured(&page)["path"], "leaf.md");
    assert_eq!(structured(&page)["newPath"], Value::Null);

    let item = call(
        "update_collection_item_body",
        json!({ "path": "TASKS/A.md", "body": "Item\n", "sourceVersion": version(root, "tasks/a.md") }),
    )
    .await;
    assert_eq!(structured(&item)["path"], "tasks/a.md");

    let collection = call(
        "write_collection_readme",
        json!({ "collectionPath": "TASKS", "content": "Board\n", "sourceVersion": version(root, "tasks/README.md") }),
    )
    .await;
    assert_eq!(structured(&collection)["path"], "tasks/README.md");
    assert_eq!(structured(&collection)["collectionPath"], "tasks");
    assert_eq!(
        collection.content[0].text,
        "Updated Collection README for tasks."
    );

    let metadata = call(
        "update_page_metadata",
        json!({ "path": "LEAF.md", "icon": "X" }),
    )
    .await;
    assert_eq!(metadata.content[0].text, "Updated metadata for leaf.md.");
    assert_eq!(structured(&metadata)["page"]["path"], "leaf.md");
    let item_metadata = call(
        "update_collection_item_metadata",
        json!({ "path": "TASKS/A.md", "icon": "Y" }),
    )
    .await;
    assert_eq!(
        item_metadata.content[0].text,
        "Updated metadata for Collection item tasks/a.md."
    );
    let fields = call(
        "update_collection_item_fields",
        json!({ "path": "TASKS/A.md", "fields": { "Points": 3 } }),
    )
    .await;
    assert_eq!(fields.content[0].text, "Updated fields for tasks/a.md.");
    let no_fields = call(
        "update_collection_item_fields",
        json!({ "path": "TASKS/A.md", "fields": {} }),
    )
    .await;
    assert_eq!(
        no_fields.content[0].text,
        "No field changes for tasks/a.md."
    );

    let renamed = call(
        "rename_content",
        json!({ "from": "DRAFTS/inner", "to": "DRAFTS/renamed" }),
    )
    .await;
    assert_eq!(structured(&renamed)["oldPath"], "drafts/inner");
    assert_eq!(structured(&renamed)["newPath"], "drafts/renamed");

    let moved = call(
        "move_content",
        json!({ "from": "LINKS.md", "toParent": "DRAFTS" }),
    )
    .await;
    assert_eq!(structured(&moved)["oldPath"], "links.md");
    assert_eq!(structured(&moved)["newPath"], "drafts/links.md");
    let relocations = host.relocations.lock().unwrap().clone();
    assert_eq!(
        relocations.last().unwrap()["relocations"],
        json!([{ "from": "links.md", "to": "drafts/links.md", "converted": false }])
    );

    let leaf = call("convert_page_to_leaf", json!({ "path": "SOLO/readme.md" })).await;
    assert_eq!(structured(&leaf)["oldPath"], "solo/README.md");
    assert_eq!(structured(&leaf)["newPath"], "solo.md");

    let deleted = call("delete_page", json!({ "path": "DRAFTS/LINKS.md" })).await;
    assert_eq!(deleted.content[0].text, "Deleted Page drafts/links.md.");
    assert_eq!(structured(&deleted)["deletedRoot"], "drafts/links.md");
}

#[tokio::test]
async fn create_page_selects_collection_templates_and_publishes_their_actual_sources() {
    let fixture = index_fixture();
    let project = &fixture.project;
    write(
        &project.join("tasks/schema.yaml"),
        "nested_items: true\ncolumns:\n  - { name: Status, type: text, default: Todo }\n  - { name: Points, type: number, default: 1 }\n  - { name: Key, type: unique_id, next: 5 }\n  - { name: Agenda, type: relation, relation: tasks, limit: one }\nviews: []\ntemplates: { default: default }\n",
    );
    write(
        &project.join("tasks/.templates/default/README.md"),
        "---\ntitle: Default template\nicon: F\ndescription: Folder summary\ncover: { type: color, value: blue }\nStatus: Scheduled\nPoints: 4\nKey: 77\nAgenda: .templates/default/agenda.md\n---\nInherited body\n",
    );
    write(
        &project.join("tasks/.templates/default/agenda.md"),
        "---\ntitle: Agenda\n---\nAgenda body\n",
    );
    write(
        &project.join("tasks/.templates/none.md"),
        "---\ntitle: Explicit leaf\n---\nSecond body\n",
    );
    write(
        &project.join("tasks/.templates/nested/README.md"),
        "---\ntitle: Nested template\n---\nNested body\n",
    );
    let nested_schema = "columns: [{ name: Note, type: text }]\nviews: []\n";
    write(
        &project.join("tasks/.templates/nested/schema.yaml"),
        nested_schema,
    );

    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let target = root_target(&fixture);
    for (index, (title, body, expected_body)) in [
        ("Inherited", None, "Inherited body\n"),
        ("Cleared", Some(""), ""),
        ("Replaced", Some("Replacement\n"), "Replacement\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut input = json!({"parentPath": "tasks", "title": title});
        if let Some(body) = body {
            input["content"] = json!(body);
        }
        if title == "Replaced" {
            input["properties"] = json!({"Points": 9});
            input["icon"] = json!("R");
            input["description"] = json!("New summary");
            input["cover"] = json!({"type":"color","value":"red"});
        }
        if title == "Cleared" {
            input["icon"] = Value::Null;
            input["description"] = Value::Null;
            input["cover"] = Value::Null;
        }
        let result = call_tool(&host, Some(&target), "create_page", input).await;
        let created = structured(&result);
        let head = format!("tasks/{title}/README.md");
        let agenda = format!("tasks/{title}/agenda.md");
        assert_eq!(created["path"], head);
        assert_eq!(created["page"]["meta"]["title"], title);
        assert_eq!(created["page"]["body"], expected_body);
        let (icon, description, color) = match title {
            "Cleared" => (Value::Null, Value::Null, Value::Null),
            "Replaced" => (json!("R"), json!("New summary"), json!("red")),
            _ => (json!("F"), json!("Folder summary"), json!("blue")),
        };
        assert_eq!(created["page"]["meta"]["icon"], icon);
        assert_eq!(created["page"]["meta"]["description"], description);
        assert_eq!(created["page"]["meta"]["cover"]["value"], color);
        assert_eq!(created["page"]["meta"]["extra"]["Status"], "Scheduled");
        assert_eq!(
            created["page"]["meta"]["extra"]["Points"],
            if title == "Replaced" { 9 } else { 4 }
        );
        assert_eq!(
            created["page"]["meta"]["extra"]["Agenda"],
            format!("{title}/agenda.md")
        );
        assert_eq!(created["page"]["meta"]["extra"]["Key"], 5 + index as u64);
        assert!(
            created["changedPaths"]
                .as_array()
                .unwrap()
                .contains(&json!(&agenda))
        );
        assert!(
            created["changedPaths"]
                .as_array()
                .unwrap()
                .contains(&json!("tasks/schema.yaml"))
        );
        assert!(
            fs::read_to_string(project.join(agenda))
                .unwrap()
                .contains("Agenda body\n")
        );
        let read = call_tool(
            &host,
            Some(&target),
            "read_collection_item",
            json!({"path": head}),
        )
        .await;
        assert!(created["sourceVersion"].is_string());
        assert_eq!(created["sourceVersion"], structured(&read)["sourceVersion"]);
    }

    for (title, template, expected_path, body) in [
        (
            "Leaf",
            json!({"slug": "none"}),
            "tasks/Leaf.md",
            "Second body\n",
        ),
        ("Plain", json!({"mode": "none"}), "tasks/Plain.md", ""),
        (
            "Nested",
            json!({"slug": "nested"}),
            "tasks/Nested/README.md",
            "Nested body\n",
        ),
    ] {
        let result = call_tool(
            &host,
            Some(&target),
            "create_page",
            json!({
                "parentPath": "tasks", "title": title, "template": template,
            }),
        )
        .await;
        let created = structured(&result);
        assert_eq!(created["path"], expected_path);
        assert_eq!(created["page"]["body"], body);
        assert_eq!(created["page"]["meta"]["extra"]["Status"], "Todo");
        assert_eq!(created["warnings"], json!([]));
    }
    assert_eq!(
        fs::read_to_string(project.join("tasks/Nested/schema.yaml")).unwrap(),
        nested_schema
    );

    let result = call_tool(&host, Some(&target), "query_collection_items", json!({"collectionPath": "tasks", "filter": [{"field": "Status", "op": "eq", "value": "Scheduled"}]})).await;
    let mut matches = titles(&structured(&result)["items"]);
    matches.sort_unstable();
    assert_eq!(matches, ["Cleared", "Inherited", "Replaced"]);
    let schema = svode_core::collections::engine::read_collection_schema(
        &project.to_string_lossy(),
        "tasks",
    )
    .unwrap();
    assert_eq!(
        schema.templates.unwrap().default.as_deref(),
        Some("default")
    );
}

#[tokio::test]
async fn create_page_template_failures_leave_sources_order_and_number_unchanged() {
    let fixture = index_fixture();
    let project = &fixture.project;
    write(
        &project.join("tasks/schema.yaml"),
        "columns: [{ name: Points, type: number }, { name: Key, type: unique_id, next: 5 }]\nviews: []\ntemplates: { default: broken }\n",
    );
    write(
        &project.join("tasks/.templates/broken/agenda.md"),
        "---\ntitle: Agenda\n---\n",
    );
    write(
        &project.join("tasks/.templates/preset.md"),
        "---\ntitle: Preset\n---\nBody\n",
    );
    write(
        &project.join(".svode/order.json"),
        r#"{"tasks":["alpha.md","beta.md"]}"#,
    );
    let host = indexed_host(&fixture, FixtureHost::new(None)).await;
    let denying_host = FixtureHost::denying_mutations();
    let target = root_target(&fixture);
    let default_head = project.join("tasks/.templates/broken/README.md");
    write(&default_head, "---\ntitle: Default\n---\n");
    fs::remove_file(default_head).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            project.join("child/brief.md"),
            project.join("tasks/.templates/other-space.md"),
        )
        .unwrap();
        let cross_space = call_tool(
            &host,
            Some(&target),
            "create_page",
            json!({
                "parentPath":"tasks","title":"Cross Space","template":{"slug":"other-space"}
            }),
        )
        .await;
        assert!(cross_space.is_error);
        assert_eq!(
            cross_space.structured_content.unwrap()["error"]["code"],
            "PATH_IN_OTHER_SPACE"
        );
    }
    let before_schema = fs::read(project.join("tasks/schema.yaml")).unwrap();
    let before_order = fs::read(project.join(".svode/order.json")).unwrap();
    let initial: std::collections::BTreeSet<_> = fs::read_dir(project.join("tasks"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();

    for args in [
        json!({"parentPath":"tasks","title":"Broken"}),
        json!({"parentPath":"tasks","title":"Unknown","template":{"slug":"absent"}}),
        json!({"parentPath":"tasks","title":"Empty","template":{"slug":""}}),
        json!({"parentPath":"tasks","title":"Path","template":{"slug":"broken/agenda"}}),
        json!({"parentPath":"tasks","title":"Both","template":{"slug":"preset","mode":"none"}}),
        json!({"parentPath":"tasks","title":"Null","template":null}),
        json!({"parentPath":"notes.md","title":"Outside","template":{"slug":"preset"}}),
        json!({"parentPath":"tasks","title":" Alpha ","template":{"slug":"preset"}}),
        json!({"parentPath":"tasks","title":"Wrong","template":{"slug":"preset"},"properties":{"Points":"invalid"}}),
        json!({"parentPath":"tasks","title":"ReadOnly","template":{"slug":"preset"},"properties":{"Key":10}}),
    ] {
        let result = call_tool(&host, Some(&target), "create_page", args.clone()).await;
        assert!(result.is_error, "{args}: {result:?}");
    }
    let denied = call_tool(
        &denying_host,
        Some(&target),
        "create_page",
        json!({
            "parentPath":"tasks","title":"Refused","template":{"slug":"preset"}
        }),
    )
    .await;
    assert!(denied.is_error);
    assert!(project.join("notes.md").is_file());
    assert_eq!(
        fs::read(project.join("tasks/schema.yaml")).unwrap(),
        before_schema
    );
    assert_eq!(
        fs::read(project.join(".svode/order.json")).unwrap(),
        before_order
    );
    assert_eq!(
        fs::read_dir(project.join("tasks"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>(),
        initial
    );

    fs::remove_dir_all(project.join("tasks/.templates/broken")).unwrap();
    let fallback = call_tool(
        &host,
        Some(&target),
        "create_page",
        json!({"parentPath":"tasks","title":"Broken"}),
    )
    .await;
    let fallback = structured(&fallback);
    assert_eq!(fallback["path"], "tasks/Broken.md");
    assert_eq!(fallback["warnings"][0]["kind"], "default_template_missing");
    assert!(
        fallback["warnings"][0]["message"]
            .as_str()
            .unwrap()
            .contains("broken")
    );
    let schema = svode_core::collections::engine::read_collection_schema(
        &project.to_string_lossy(),
        "tasks",
    )
    .unwrap();
    assert_eq!(schema.templates.unwrap().default.as_deref(), Some("broken"));
}
