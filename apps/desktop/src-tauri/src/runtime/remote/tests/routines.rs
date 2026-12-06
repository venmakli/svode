use super::*;
use local::LocalHostIntent::JoinOnly;
use svode_core::routines::{
    model::RoutineDefinition, operational, parser::serialize_definition, storage,
};

const ROUTINE_ID: &str = "01arz3ndektsv4rrffq69g5fav";
const ACTOR_ID: &str = "01arz3ndektsv4rrffq69g5faw";

fn manual_definition(name: &str, body: &str) -> Value {
    json!({
        "name":name, "trigger":{"type":"manual"},
        "action":{"type":"run_agent","executor":format!("agent:{ACTOR_ID}")}, "body":body
    })
}

fn git(home: &Path, project: &Path, args: &[&str]) {
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(project)
            .args(args)
            .env("HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap()
            .success()
    );
}

fn owner(project: &Path, space: &Path, space_id: &str, owner_path: &str) -> Value {
    json!({
        "projectPath":project,"spacePath":space,"spaceId":space_id,"ownerPath":owner_path,
        "ownerKind":if owner_path == "." {"registered_space"} else {"collection_directory"}
    })
}

async fn routed(
    routes: &RemoteRoutes,
    label: &str,
    operation: &str,
    params: Value,
) -> Result<Value, RuntimeError> {
    let route = routes.route_call(label, operation, &params)?.unwrap();
    route.call(operation, params, None).await
}

async fn owner_signal(
    notices: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    project: &Path,
    space: &Path,
    kind: &str,
    owner_path: &str,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let notice = notices.recv().await.unwrap();
            if notice["name"] == "routines:invalidated"
                && notice["payload"]["ownerPath"] == owner_path
                && notice["payload"]["ownerKind"] == kind
                && notice["payload"]["spacePath"] == json!(space)
            {
                assert_eq!(notice["payload"]["projectPath"], json!(project));
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {kind} {space:?}/{owner_path} definition invalidation"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_routine_definitions_use_exact_host_owner_without_execution() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(110), exercise(binary))
        .await
        .expect("prepared definition route scenario");
}

async fn exercise(binary: PathBuf) {
    let fixture = tempfile::Builder::new()
        .prefix("sv-routine-")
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
    let actual = root.join("actual");
    let alias = root.join("selected");
    let other = root.join("other");
    let malformed = root.join("malformed");
    let make = |project: &Path, body: &str| {
        scaffold::scaffold(project, "Same project", "", "", scaffold::Storage::Own).unwrap();
        let child = project.join("notes");
        scaffold::scaffold(&child, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
        let id = scaffold::connect_child(project, "notes", "Notes", "", None)
            .unwrap()
            .id;
        // An inherited portable Actor reference and four existing exact-owner
        // definitions, all with the same portable routine id in each copy.
        fs::write(project.join(".svode/agent-actors.json"), serde_json::to_vec(&json!({"schemaVersion":2,"actors":[{"id":ACTOR_ID,"name":"Fixture Actor","binding":{"participant":true}}]})).unwrap()).unwrap();
        for space in [project, &child] {
            let tasks = space.join("Tasks");
            fs::create_dir_all(&tasks).unwrap();
            fs::write(tasks.join("schema.yaml"), "fields: []\nviews: []\n").unwrap();
            fs::write(tasks.join("Task.md"), "---\ntitle: Task\n---\nItem\n").unwrap();
            for dir in [space, &tasks] {
                fs::create_dir_all(dir.join(".routines")).unwrap();
                let definition: RoutineDefinition =
                    serde_json::from_value(manual_definition("Existing", body)).unwrap();
                fs::write(
                    dir.join(".routines/existing.md"),
                    serialize_definition(&definition, ROUTINE_ID).unwrap(),
                )
                .unwrap();
            }
        }
        // A separate Collection receives only a later external source edit;
        // its invalidation cannot be an echo of the CRUD scenarios below.
        let external = child.join("External");
        fs::create_dir_all(external.join(".routines")).unwrap();
        fs::write(external.join("schema.yaml"), "fields: []\nviews: []\n").unwrap();
        let definition: RoutineDefinition =
            serde_json::from_value(manual_definition("Existing", body)).unwrap();
        fs::write(
            external.join(".routines/existing.md"),
            serialize_definition(&definition, ROUTINE_ID).unwrap(),
        )
        .unwrap();
        git(&home, project, &["init", "-q"]);
        git(&home, project, &["config", "user.name", "Routine fixture"]);
        git(
            &home,
            project,
            &["config", "user.email", "routine@example.invalid"],
        );
        git(&home, project, &["add", "."]);
        git(&home, project, &["commit", "-qm", "Fixture"]);
        id
    };
    let child_id = make(&actual, "First copy source\n");
    make(&other, "Second copy source\n");
    // Portable registration and definition identities deliberately match.
    fs::copy(
        actual.join(".svode/config.json"),
        other.join(".svode/config.json"),
    )
    .unwrap();
    scaffold::scaffold(&malformed, "Unreadable", "", "", scaffold::Storage::Own).unwrap();
    fs::write(malformed.join(".svode/config.json"), "{").unwrap();
    symlink(&actual, &alias).unwrap();
    registry::add(&config, "primary", alias.to_str().unwrap()).unwrap();
    registry::add(&config, "other", other.to_str().unwrap()).unwrap();
    registry::add(&config, "malformed", malformed.to_str().unwrap()).unwrap();
    let installed = InstalledProcess {
        binary,
        home: home.clone(),
        config: config.clone(),
        data: config.clone(),
        project: actual.clone(),
    };
    let mut process = installed.spawn();
    let routes = RemoteRoutes::client_only(config);
    let host = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if let Ok(host) = routes.local_host(JoinOnly).await {
                break host;
            }
            assert!(process.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let route = routes
        .open_local_project("main", host, alias.clone())
        .await
        .unwrap();
    let reader = routes
        .open_local_project(
            "reader",
            routes.local_host(JoinOnly).await.unwrap(),
            actual.clone(),
        )
        .await
        .unwrap();
    let second = routes
        .open_local_project(
            "other",
            routes.local_host(JoinOnly).await.unwrap(),
            other.clone(),
        )
        .await
        .unwrap();
    assert!(route.is_prepared_local() && reader.is_prepared_local() && second.is_prepared_local());
    assert_eq!(route.address, reader.address);
    assert_ne!(route.address, second.address);
    let child = alias.join("notes");
    let actual_child = actual.join("notes");
    let call = |operation, params| routed(&routes, "main", operation, params);
    let mut channels = Vec::new();
    for (window, client, project) in [
        ("main", &route, &alias),
        ("reader", &reader, &actual),
        ("other", &second, &other),
    ] {
        let (send, receive) = tokio::sync::mpsc::unbounded_channel();
        let client_clone = client.clone();
        let relay = tokio::spawn(async move {
            client_clone
                .relay_signals(|value| {
                    let _ = send.send(value);
                })
                .await;
        });
        for space in [project, &project.join("notes")] {
            client
                .set_interest(
                    SignalScope::Space {
                        project: project.to_string_lossy().into_owned(),
                        space: space.to_string_lossy().into_owned(),
                    },
                    true,
                )
                .await
                .unwrap();
            routed(
                &routes,
                window,
                "watch_space",
                json!({"space":space,"watchFiles":true}),
            )
            .await
            .unwrap();
        }
        channels.push((relay, receive));
    }
    let mut other_before = Vec::new();
    // Exact project / registered Space / Collection owners must retain their
    // portable ids and definition bytes. Catalog observations are read-only.
    for (space, canonical, id, path, kind) in [
        (&alias, &actual, "root", ".", "project"),
        (&alias, &actual, "root", "Tasks", "collection"),
        (&child, &actual_child, child_id.as_str(), ".", "space"),
        (
            &child,
            &actual_child,
            child_id.as_str(),
            "Tasks",
            "collection",
        ),
    ] {
        let params = owner(&alias, space, id, path);
        let catalog = call("routines_list", params.clone()).await.unwrap();
        assert_eq!(
            catalog["owner"],
            json!({"kind":kind,"spaceId":id,"ownerPath":path})
        );
        let rows = catalog["routines"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{catalog:?}");
        let existing = &rows[0];
        assert!(existing["routineId"].is_string(), "{existing:?}");
        assert!(
            existing["diagnostics"].as_array().unwrap().is_empty(),
            "{existing:?}"
        );
        assert_eq!(existing["definition"]["body"], "First copy source\n");
        assert_eq!(existing["name"], "Existing");
        assert!(existing["nextRunAt"].is_null() && existing["lastRun"].is_null());
        let source = canonical.join(path).join(".routines/existing.md");
        let bytes = fs::read(&source).unwrap();
        let refresh = routed(
            &routes,
            "reader",
            "routines_refresh",
            owner(&actual, canonical, id, path),
        )
        .await
        .unwrap();
        assert_eq!(catalog["catalogFingerprint"], refresh["catalogFingerprint"]);
        assert_eq!(catalog["routines"], refresh["routines"]);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        let second_space = other.join(canonical.strip_prefix(&actual).unwrap());
        let second_params = owner(&other, &second_space, id, path);
        let second_catalog = routed(&routes, "other", "routines_list", second_params.clone())
            .await
            .unwrap();
        assert_eq!(
            second_catalog["routines"][0]["routineId"],
            existing["routineId"]
        );
        assert_eq!(
            second_catalog["routines"][0]["definition"]["body"],
            "Second copy source\n"
        );
        other_before.push((
            second_params,
            second_catalog["catalogFingerprint"].clone(),
            second_space.join(path).join(".routines/existing.md"),
        ));

        // Existing owner name conflict, then a distinct definition, with
        // snapshots visible through the other window and exact CAS deletion.
        let mut creation = params.clone();
        creation["definition"] = manual_definition(" existing ", "Duplicate\n");
        let conflict = call("routines_create", creation.clone()).await.unwrap();
        assert_eq!(conflict["status"], "name_conflict", "{conflict:?}");
        assert_eq!(conflict["conflict"]["owner"], catalog["owner"]);
        creation["definition"] = manual_definition("Created", "Managed draft\n");
        let created = call("routines_create", creation).await.unwrap();
        assert_eq!(created["status"], "applied", "{created:?}");
        assert_eq!(created["snapshot"]["routines"].as_array().unwrap().len(), 2);
        let item = created["snapshot"]["routines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["routineId"] == created["routineId"])
            .unwrap();
        let routine_id = created["routineId"].clone();
        let fingerprint = item["fingerprint"].clone();
        let created_path = canonical.join(item["path"].as_str().unwrap());
        assert!(created_path.is_file(), "{created_path:?}");
        for (index, project, space) in [(0, &alias, space), (1, &actual, canonical)] {
            owner_signal(&mut channels[index].1, project, space, kind, path).await;
        }
        let mut edit = params.clone();
        edit["routineId"] = routine_id.clone();
        edit["expectedFingerprint"] = fingerprint.clone();
        edit["definition"] = manual_definition("Revised", "Managed revised\n");
        edit["materializeFilename"] = json!(true);
        let updated = call("routines_update", edit.clone()).await.unwrap();
        assert_eq!(updated["status"], "applied", "{updated:?}");
        let new_item = updated["snapshot"]["routines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["routineId"] == routine_id)
            .unwrap();
        assert_eq!(new_item["name"], "Revised");
        assert_ne!(new_item["fingerprint"], fingerprint);
        let new_path = canonical.join(new_item["path"].as_str().unwrap());
        assert!(new_path.is_file() && !created_path.exists());
        let new_bytes = fs::read(&new_path).unwrap();
        edit["definition"] = manual_definition("Not saved", "Stale edit\n");
        let stale = call("routines_update", edit).await.unwrap();
        assert_eq!(stale["status"], "stale", "{stale:?}");
        assert_eq!(stale["currentFingerprint"], new_item["fingerprint"]);
        assert_eq!(fs::read(&new_path).unwrap(), new_bytes);
        let mut remove = params.clone();
        remove["routineId"] = routine_id;
        remove["expectedFingerprint"] = fingerprint;
        assert_eq!(
            call("routines_delete", remove.clone()).await.unwrap()["status"],
            "stale"
        );
        remove["expectedFingerprint"] = new_item["fingerprint"].clone();
        let deleted = call("routines_delete", remove).await.unwrap();
        assert_eq!(deleted["status"], "applied");
        assert_eq!(deleted["snapshot"]["routines"], catalog["routines"]);
        assert!(!new_path.exists());
        assert_eq!(fs::read(&source).unwrap(), bytes);
    }
    // An external change in a different nested Collection uses the actual
    // shared watcher. No managed write to this exact owner has happened.
    for (_, rx) in &mut channels {
        while rx.try_recv().is_ok() {}
    }
    let external_owner = owner(&alias, &child, &child_id, "External");
    let before_external = call("routines_list", external_owner.clone()).await.unwrap();
    let source = actual_child.join("External/.routines/existing.md");
    let replacement: RoutineDefinition =
        serde_json::from_value(manual_definition("Existing", "Externally changed\n")).unwrap();
    fs::write(
        &source,
        serialize_definition(&replacement, ROUTINE_ID).unwrap(),
    )
    .unwrap();
    owner_signal(&mut channels[0].1, &alias, &child, "collection", "External").await;
    owner_signal(
        &mut channels[1].1,
        &actual,
        &actual_child,
        "collection",
        "External",
    )
    .await;
    let refreshed = call("routines_refresh", external_owner).await.unwrap();
    assert_ne!(
        refreshed["catalogFingerprint"],
        before_external["catalogFingerprint"]
    );
    assert_eq!(
        refreshed["routines"][0]["routineId"],
        before_external["routines"][0]["routineId"]
    );
    assert_eq!(
        refreshed["routines"][0]["definition"]["body"],
        "Externally changed\n"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(400), async {
            loop {
                let value = channels[2].1.recv().await.unwrap();
                if value["name"] == "routines:invalidated" {
                    break;
                }
            }
        })
        .await
        .is_err()
    );
    for (params, fingerprint, other_path) in other_before {
        assert_eq!(
            routed(&routes, "other", "routines_refresh", params)
                .await
                .unwrap()["catalogFingerprint"],
            fingerprint
        );
        assert!(
            fs::read_to_string(other_path)
                .unwrap()
                .contains("Second copy source")
        );
    }

    // The built-in Collection and portable Actor reference projections
    // read the same host source, not a synthetic local catalog.
    let items = call(
        "query_collection_items",
        json!({"space":child,"projectPath":alias,"collectionPath":"Tasks"}),
    )
    .await
    .unwrap();
    assert_eq!(items.as_array().unwrap().len(), 1, "{items:?}");
    assert_eq!(items[0]["path"], "Tasks/Task.md");
    let references = call(
        "agent_actors_preview_delete_references",
        json!({"projectPath":alias,"ownerPath":alias,"actorId":ACTOR_ID}),
    )
    .await
    .unwrap();
    assert_eq!(references["actorId"], ACTOR_ID);
    // The local Actor surface uses the selected alias for owner labels,
    // whereas the reference identity remains the host's actual owner key.
    for (directory, canonical) in [(&alias, &actual), (&child, &actual_child)] {
        assert!(
            references["references"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["ownerPath"] == json!(directory)
                    && row["path"] == json!(directory.join(".routines/existing.md"))
                    && row["routineId"] == format!("{}:existing", canonical.display())),
            "{references:?}"
        );
    }
    // Wrong window and inconsistent Space identity refuse before write.
    let mut wrong = owner(&alias, &child, "unregistered", ".");
    wrong["definition"] = manual_definition("Wrong owner", "Do not save\n");
    assert!(call("routines_create", wrong).await.is_err());
    let local_root = owner(&alias, &alias, "root", ".");
    assert!(matches!(
        routes.route_call("other", "routines_list", &local_root),
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        routes.route_call("unbound", "routines_list", &local_root),
        Err(RuntimeError::AddressDenied)
    ));
    assert!(
        call("routines_list", owner(&alias, &child, &child_id, "Unknown"))
            .await
            .is_err()
    );

    // Existing repository-access policy refuses mutation of a changed
    // remote destination until that repository's authority is established.
    let bare = root.join("local-bare.git");
    git(
        &home,
        &actual,
        &["init", "--bare", "-q", bare.to_str().unwrap()],
    );
    git(
        &home,
        &actual,
        &["remote", "add", "origin", bare.to_str().unwrap()],
    );
    let access = call("repository_access_get", json!({"spacePath":alias}))
        .await
        .unwrap();
    assert_eq!(access["status"], "unknown");
    let mut pending = local_root.clone();
    pending["definition"] = manual_definition("Denied", "Do not write\n");
    assert!(
        matches!(call("routines_create",pending).await,Err(RuntimeError::Operation{ref code,..}) if code=="repository_access_denied")
    );
    git(&home, &actual, &["remote", "remove", "origin"]);
    assert_eq!(
        call("routines_list", local_root.clone()).await.unwrap()["routines"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Enabled automatic definitions can roundtrip, but no execution owner
    // is exposed in this slice. There is no scheduler, claim or run here.
    let mut daily = local_root.clone();
    daily["definition"] = json!({"name":"Schedule definition","enabled":true,"trigger":{"type":"schedule","cron":"* * * * *","timeBasis":{"mode":"local"},"missedRuns":"skip"},"action":{"type":"run_agent","executor":format!("agent:{ACTOR_ID}")},"body":"Definition only\n"});
    let created = call("routines_create", daily).await.unwrap();
    assert_eq!(created["status"], "applied", "{created:?}");
    let scheduled = created["snapshot"]["routines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["routineId"] == created["routineId"])
        .unwrap();
    // Creation always normalizes automatic definitions to disabled. A
    // subsequent explicit edit persists the enabled portable value.
    assert_eq!(scheduled["enabled"], false);
    let scheduled_id = scheduled["routineId"].as_str().unwrap();
    let mut enable = local_root.clone();
    enable["routineId"] = json!(scheduled_id);
    enable["expectedFingerprint"] = scheduled["fingerprint"].clone();
    enable["materializeFilename"] = json!(false);
    enable["definition"] = scheduled["definition"].clone();
    enable["definition"]["enabled"] = json!(true);
    let enabled = call("routines_update", enable).await.unwrap();
    assert_eq!(enabled["status"], "applied", "{enabled:?}");
    let scheduled = enabled["snapshot"]["routines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["routineId"] == scheduled_id)
        .unwrap();
    assert_eq!(scheduled["enabled"], true);
    assert!(scheduled["nextRunAt"].is_null() && scheduled["lastRun"].is_null());
    let mut dispatch = local_root.clone();
    dispatch["routineId"] = json!(scheduled_id);
    assert!(matches!(
        call("routines_dispatch_manual", dispatch).await,
        Err(RuntimeError::CapabilityUnavailable)
    ));
    let store = actual.join(".svode/routines.db");
    if store.exists() {
        let pool = storage::reopen_current_pool(&store).await.unwrap();
        assert!(
            operational::schedule_state(&pool, ".", scheduled_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            operational::latest_run(&pool, ".", scheduled_id)
                .await
                .unwrap()
                .is_none()
        );
        pool.close().await;
    }

    // Unreadable configuration at the selected registration retains the
    // same existing typed definition error, with no fallback store/runtime.
    let address = ProjectAddress {
        machine_id: route.address.machine_id,
        project_id: "malformed".into(),
    };
    let opening = routes
        .open_local_registered_project(
            "main",
            routes.local_host(JoinOnly).await.unwrap(),
            address,
            true,
        )
        .await
        .unwrap();
    assert!(matches!(
        opening,
        local::RegisteredLocalOpening::ConfigUnreadable { .. }
    ));
    let error: RuntimeError = svode_runtime::error::AppError::from(
        svode_core::space_config::SpaceConfigError::Unreadable(
            svode_core::space_config::Unreadable::NotJson,
        ),
    )
    .into();
    assert_eq!(
        serde_json::to_value(
            routes
                .route_call(
                    "main",
                    "routines_list",
                    &owner(&malformed, &malformed, "root", ".")
                )
                .err()
                .unwrap()
        )
        .unwrap(),
        serde_json::to_value(error).unwrap()
    );
    assert!(!malformed.join(".svode/routines.db").exists());
    assert!(matches!(
        routes.route_call("main", "routines_list", &local_root),
        Err(RuntimeError::AddressDenied)
    ));
    process.kill().await.unwrap();
    assert!(
        routed(
            &routes,
            "reader",
            "routines_list",
            owner(&actual, &actual, "root", ".")
        )
        .await
        .is_err()
    );
    for (relay, _) in channels {
        relay.abort();
    }
}
