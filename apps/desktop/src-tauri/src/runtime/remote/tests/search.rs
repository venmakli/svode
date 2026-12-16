//! Actual cold local server: Search uses registered short sessions, not
//! project-window admission, even while the window retains another copy.
use super::*;
use crate::ssh::catalog::copies::CopyContext;
use local::LocalHostIntent::JoinOnly;
use svode_core::runtime::identity::RuntimeIdentity;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};

async fn detached_call(
    routes: &RemoteRoutes,
    operation: &str,
    params: Value,
) -> Result<Value, RuntimeError> {
    // The same typed native routing decision, exact saved record, and
    // detached channel used by the Home Tauri adapter.
    let path = routes
        .saved_local_search_path("home", operation, &params, None)?
        .ok_or(RuntimeError::AddressDenied)?;
    let route = routes.saved_local_search_route(&path).await?;
    let result = route.call(operation, params, None).await;
    route.close();
    result
}

/// The common RequestSession reconciliation intentionally maintains the
/// derived Routine observation baseline. It must schedule or launch no run.
async fn assert_no_routine_runs(project: &Path) {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    for space in [project.to_owned(), project.join("notes")] {
        let file = space.join(".svode/routines.db");
        if !file.exists() {
            continue;
        }
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(file).read_only(true))
            .await
            .unwrap();
        for table in [
            "routine_runs",
            "routine_event_queue",
            "routine_automatic_leases",
        ] {
            let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(
                count, 0,
                "Search unexpectedly admitted Routine work in {table}"
            );
        }
        pool.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_home_search_reads_two_registered_sources_without_operational_admission() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(100), exercise(binary))
        .await
        .expect("registered Home Search process scenario");
}

async fn exercise(binary: PathBuf) {
    let fixture = tempfile::Builder::new()
        .prefix("sv-search-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let home = root.join("home");
    let config = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/svode-test")
    } else {
        home.join("config/svode-test")
    };
    fs::create_dir_all(&config).unwrap();
    let a = root.join("copy-a");
    let b = root.join("copy-b");
    let unregistered = root.join("unregistered");
    let make = |project: &Path, label: &str| {
        scaffold::scaffold(project, "Same name", "", "", scaffold::Storage::Own).unwrap();
        let notes = project.join("notes");
        scaffold::scaffold(&notes, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
        let id = scaffold::connect_child(project, "notes", "Notes", "", None)
            .unwrap()
            .id;
        fs::write(
            notes.join("draft.md"),
            format!("---\ntitle: Draft {label}\n---\nneedle{label} [Link](companion.md)\n"),
        )
        .unwrap();
        fs::write(
            notes.join("companion.md"),
            format!("---\ntitle: Companion {label}\n---\n"),
        )
        .unwrap();
        id
    };
    let child = make(&a, "alpha");
    make(&b, "beta");
    make(&unregistered, "unknown");
    // Identical portable child IDs cannot identify the physical copy.
    fs::copy(a.join(".svode/config.json"), b.join(".svode/config.json")).unwrap();
    for (id, path) in [("alpha", &a), ("beta", &b)] {
        registry::add(&config, id, path.to_str().unwrap()).unwrap();
        svode_core::git::ops::ensure_svode_gitignore(path).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Search Fixture"],
            vec!["config", "user.email", "search@example.invalid"],
            vec!["config", "commit.gpgsign", "false"],
            vec!["add", "."],
            vec!["commit", "-qm", "Fixture"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(path)
                    .args(args)
                    .env("HOME", &home)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
    let registry_file = registry::file(&config);
    let before = fs::read(&registry_file).unwrap();
    let original_head = fs::read(b.join(".git/HEAD")).unwrap();
    let original_index = fs::read(b.join(".git/index")).unwrap();
    let routes = RemoteRoutes::client_only(config.clone());

    // No registered search starts a missing host. Start the test's isolated
    // on-demand server explicitly, with no selected/operational projects.
    assert!(matches!(
        routes.local_host(JoinOnly).await,
        Err(RuntimeError::RuntimeUnavailable)
    ));
    ensure_protected_anchor(&config);
    // Hold a synthetic competing claim on `b` before protected startup so
    // Search/reindex refuses until the claim releases and startup rescans.
    let identity = Arc::new(RuntimeHost::open(&config).unwrap());
    let observer = LocalOwner::embedded(&identity).unwrap();
    let competing = observer.claim_project(&b).unwrap();
    let startup = svode_runtime::local::lock_startup(&config).await.unwrap();
    fs::write(
        startup.directory().join("demand.json"),
        serde_json::to_vec(&json!({
            "paths": [],
            "guarantees": Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager,
                action: OwnerAction::ConfigureSupervisor,
            }
        }))
        .unwrap(),
    )
    .unwrap();
    drop(startup);
    let mut server = Command::new(&binary)
        .arg("--serve-on-demand")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let host = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(host) = routes.local_host(JoinOnly).await {
                break host;
            }
            assert!(server.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let (machine, caller) = RuntimeIdentity::read_local(&config).unwrap();
    let records = routes
        .registered_copy_records(machine.id, caller)
        .await
        .unwrap();
    let context = CopyContext::Client {
        machine,
        caller,
        registered: Some(records),
    };
    let a_record = context.local_path(a.to_str().unwrap()).unwrap();
    let b_record = context.local_path(b.to_str().unwrap()).unwrap();
    let query = |project: &Path, q: &str| {
        json!({
            "projectPath": project, "scope": {"kind":"project"}, "query":q,
        })
    };
    let read = |operation, params| detached_call(&routes, operation, params);

    // While the competing embedded claim is held on `b`, protected startup
    // denies both operational and metadata admission without creating stores.
    assert!(matches!(
        routes.linked_local_route(&b_record, false, false).await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(routes.window("home").is_none());
    assert!(!b.join(".svode/index.db").exists());
    assert!(
        read(
            "get_knowledge_documents",
            query(&unregistered, "needleunknown")
        )
        .await
        .is_err()
    );
    assert!(!unregistered.join(".svode/index.db").exists());
    assert!(
        routes
            .saved_local_search_path(
                "home",
                "get_knowledge_documents",
                &query(&b, "needle"),
                Some(1)
            )
            .unwrap()
            .is_none()
    );
    assert!(
        routes
            .saved_local_search_path(
                "home",
                "read_page",
                &json!({"space":b.join("notes"),"path":"draft.md"}),
                None
            )
            .unwrap()
            .is_none()
    );

    // A metadata-backed cache is still one physical writer. A competing
    // embedded claim cannot be silently bypassed by Search or its repair.
    assert!(
        read("get_knowledge_documents", query(&b, "needlebeta"))
            .await
            .is_err()
    );
    assert!(
        read("reindex_project", json!({"projectPath":b}))
            .await
            .is_err()
    );
    assert!(!b.join(".svode/index.db").exists());
    assert!(!b.join("notes/.svode/index.db").exists());
    drop(competing);
    host.recheck_projects().await.unwrap();
    // No hidden operational route is allowed for a registered, unserved root.
    assert!(matches!(
        routes.linked_local_route(&b_record, false, false).await,
        Err(RuntimeError::RemoteConnectionUnavailable)
    ));

    let rows = read("list_spaces", json!({"spacePath":b})).await.unwrap();
    assert_eq!(rows[0]["id"], child);
    assert_eq!(rows[0]["path"], json!(b.join("notes")));
    let graph = read("get_knowledge_documents", json!({"projectPath":b}))
        .await
        .unwrap();
    assert_eq!(graph["status"], "complete", "{graph}");
    assert_eq!(graph["totalNodeCount"], 2, "{graph}");
    assert_eq!(graph["totalEdgeCount"], 1, "{graph}");
    let result = read("get_knowledge_documents", query(&b, "needlebeta"))
        .await
        .unwrap();
    assert_eq!(result["searchItems"][0]["title"], "Draft beta", "{result}");
    assert_eq!(result["searchItems"][0]["source"]["spaceId"], child);
    assert_eq!(result["searchItems"][0]["source"]["path"], "draft.md");
    let scope = json!({"kind":"space","spaceId":child});
    let neighbor = read(
        "get_knowledge_documents",
        json!({
            "projectPath":b, "scope":scope, "filters":{"neighbor":{
                "spaceId":child,"kind":"page","path":"draft.md"
            }}
        }),
    )
    .await
    .unwrap();
    assert!(
        neighbor["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["title"] == "Companion beta"),
        "{neighbor}"
    );
    let exact_path = b.join("notes/draft.md");
    assert_eq!(
        read(
            "project_path_exists",
            json!({"projectPath":b,"path":exact_path})
        )
        .await
        .unwrap(),
        true
    );
    assert!(
        read(
            "project_path_exists",
            json!({"projectPath":b,"path":a.join("notes/draft.md")})
        )
        .await
        .is_err()
    );
    let detached = routes
        .linked_local_route(&b_record, true, false)
        .await
        .unwrap();
    assert!(
        detached
            .call("get_knowledge_documents", query(&a, "needlealpha"), None)
            .await
            .is_err()
    );
    assert!(
        detached
            .call(
                "read_page",
                json!({"space":b.join("notes"),"path":"draft.md"}),
                None
            )
            .await
            .is_err()
    );
    detached.close();

    assert!(routes.window("home").is_none());
    assert!(matches!(
        observer.project_owner(&b).unwrap(),
        Some(owner) if owner.placement == svode_runtime::local::Placement::Standalone
    ));
    assert_no_routine_runs(&b).await;
    assert!(matches!(
        routes.linked_local_route(&b_record, false, false).await,
        Err(RuntimeError::RemoteConnectionUnavailable)
    ));
    assert!(
        LocalControl::new(config.clone(), "search-observer")
            .status()
            .await
            .unwrap()
            .unwrap()
            .work
            .is_empty()
    );
    assert_eq!(fs::read(&registry_file).unwrap(), before);
    assert_eq!(fs::read(b.join(".git/HEAD")).unwrap(), original_head);
    assert_eq!(fs::read(b.join(".git/index")).unwrap(), original_index);

    // A genuine explicit result opening uses the normal project selection
    // route. While it remains active, another saved root stays detached.
    let active = routes
        .open_local_registered_project(
            "home",
            routes.local_host(JoinOnly).await.unwrap(),
            a_record.address.clone(),
            true,
        )
        .await
        .unwrap();
    assert!(matches!(
        active,
        local::RegisteredLocalOpening::Opened { .. }
    ));
    let active = routes.window("home").unwrap();
    assert_eq!(active.address, a_record.address);
    let opened_registry = fs::read(&registry_file).unwrap();
    assert!(
        routes
            .saved_local_search_path(
                "home",
                "get_knowledge_documents",
                &query(&a, "needlealpha"),
                None
            )
            .unwrap()
            .is_none()
    );
    let normal = routes
        .route_call("home", "get_knowledge_documents", &query(&a, "needlealpha"))
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&normal, &active));
    // The ordinary active runtime builds its index asynchronously; wait
    // for readiness without introducing a second short session.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let result = normal
                .call("get_knowledge_documents", query(&a, "needlealpha"), None)
                .await
                .unwrap();
            if result["searchItems"][0]["title"] == "Draft alpha" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("ordinary active search becomes ready");

    // The unopened copy has an existing short session; after the real
    // freshness window it reconciles an ordinary external file edit.
    fs::write(
        &exact_path,
        "---\ntitle: Draft beta edited\n---\nreplacementneedle [Link](companion.md)\n",
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let changed = read("get_knowledge_documents", query(&b, "replacementneedle"))
        .await
        .unwrap();
    assert_eq!(
        changed["searchItems"][0]["title"], "Draft beta edited",
        "{changed}"
    );
    let old = read("get_knowledge_documents", query(&b, "needlebeta"))
        .await
        .unwrap();
    assert!(old["searchItems"].as_array().unwrap().is_empty(), "{old}");
    read("reindex_project", json!({"projectPath":b}))
        .await
        .unwrap();
    fs::remove_file(&exact_path).unwrap();
    assert_eq!(
        read(
            "project_path_exists",
            json!({"projectPath":b,"path":exact_path})
        )
        .await
        .unwrap(),
        false
    );
    // Unreadable root cannot be used to validate a stale result whose file
    // still exists. Do not convert this into an operational source.
    let config_file = b.join(".svode/config.json");
    let original_config = fs::read(&config_file).unwrap();
    fs::write(&config_file, "{").unwrap();
    assert!(
        read(
            "project_path_exists",
            json!({"projectPath":b,"path":b.join("notes/companion.md")})
        )
        .await
        .is_err()
    );
    fs::write(&config_file, original_config).unwrap();
    assert!(Arc::ptr_eq(&routes.window("home").unwrap(), &active));
    assert_eq!(fs::read(&registry_file).unwrap(), opened_registry);
    assert_eq!(fs::read(b.join(".git/HEAD")).unwrap(), original_head);
    assert_eq!(fs::read(b.join(".git/index")).unwrap(), original_index);
    assert!(matches!(
        observer.project_owner(&b).unwrap(),
        Some(owner) if owner.placement == svode_runtime::local::Placement::Standalone
    ));
    assert_no_routine_runs(&b).await;
    assert!(matches!(
        routes.linked_local_route(&b_record, false, false).await,
        Err(RuntimeError::RemoteConnectionUnavailable)
    ));
    // An explicit selection after preflight ends its short-session phase.
    let opened = routes
        .open_local_registered_project(
            "home",
            routes.local_host(JoinOnly).await.unwrap(),
            b_record.address.clone(),
            true,
        )
        .await
        .unwrap();
    assert!(matches!(
        opened,
        local::RegisteredLocalOpening::Opened { .. }
    ));
    assert_eq!(routes.window("home").unwrap().address, b_record.address);
    assert_eq!(
        call(
            &routes.window("home").unwrap(),
            "read_page",
            json!({"space":b.join("notes"),"path":"companion.md"})
        )
        .await["meta"]["title"],
        "Companion beta"
    );
    drop(host);
    server.kill().await.unwrap();
}
