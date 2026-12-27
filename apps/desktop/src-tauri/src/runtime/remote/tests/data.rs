use super::*;
use local::LocalHostIntent::JoinOnly;

async fn routed(
    routes: &RemoteRoutes,
    window: &str,
    operation: &str,
    params: Value,
) -> Result<Value, RuntimeError> {
    let route = routes.route_call(window, operation, &params)?.unwrap();
    route.call(operation, params, None).await
}

async fn signal(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    name: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let value = receiver.recv().await.unwrap();
            if value["name"] == name && predicate(&value["payload"]) {
                return value["payload"].clone();
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing exact-source {name}"))
}

fn relay(
    route: &Arc<RemoteProject>,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::mpsc::UnboundedReceiver<Value>,
) {
    let (send, receive) = tokio::sync::mpsc::unbounded_channel();
    let route = route.clone();
    let task = tokio::spawn(async move {
        route
            .relay_signals(|value| {
                let _ = send.send(value);
            })
            .await;
    });
    (task, receive)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_data_uses_one_owner_for_two_copies_and_degraded_recheck() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(100), exercise(binary))
        .await
        .expect("prepared data process scenario");
}

async fn exercise(binary: PathBuf) {
    let fixture = tempfile::Builder::new()
        .prefix("sv-data-")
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
    let first = root.join("first");
    let alias = root.join("selected-first");
    let other = root.join("other");
    let malformed = root.join("malformed");
    let make = |path: &Path, text: &str| {
        scaffold::scaffold(path, "Same name", "", "", scaffold::Storage::Own).unwrap();
        let child = path.join("notes");
        scaffold::scaffold(&child, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
        let id = scaffold::connect_child(path, "notes", "Notes", "", None)
            .unwrap()
            .id;
        fs::write(child.join("note.md"), text).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Data Fixture"],
            vec!["config", "user.email", "data@example.invalid"],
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
        id
    };
    let first_notes = "---\ntitle: Note\n---\nFirst source\n";
    let other_notes = "---\ntitle: Note\n---\nSecond source\n";
    let child_id = make(&first, first_notes);
    make(&other, other_notes);
    make(&malformed, "Degraded source\n");
    // Both physical copies deliberately bear the same portable Space ID.
    fs::copy(
        first.join(".svode/config.json"),
        other.join(".svode/config.json"),
    )
    .unwrap();
    let valid = fs::read(malformed.join(".svode/config.json")).unwrap();
    fs::write(malformed.join(".svode/config.json"), b"{").unwrap();
    symlink(&first, &alias).unwrap();
    registry::add(&config, "first-copy", alias.to_str().unwrap()).unwrap();
    registry::add(&config, "second-copy", other.to_str().unwrap()).unwrap();
    let installed = InstalledProcess {
        binary,
        home,
        config: config.clone(),
        data: config.clone(),
        project: first.clone(),
    };
    let mut process = installed.spawn();
    let routes = RemoteRoutes::client_only(config.clone());
    let host = tokio::time::timeout(Duration::from_secs(10), async {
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
    let open_registered = |window: &'static str, id: &'static str| {
        let routes = &routes;
        let address = host.address(id.into());
        async move {
            let local::RegisteredLocalOpening::Opened { route, .. } = routes
                .open_local_registered_project(
                    window,
                    routes.local_host(JoinOnly).await.unwrap(),
                    address,
                    false,
                )
                .await
                .unwrap()
            else {
                panic!("registered project {id} must hydrate");
            };
            route
        }
    };
    let route = open_registered("main", "first-copy").await;
    let writer = open_registered("writer", "first-copy").await;
    let second = open_registered("second", "second-copy").await;
    assert!(route.is_prepared_local() && writer.is_prepared_local() && second.is_prepared_local());
    assert_ne!(route.address, second.address);
    let child = alias.join("notes");
    let read = json!({"space":child,"path":"note.md"});
    let call = |operation, params| routed(&routes, "main", operation, params);
    let rows = call("list_spaces", json!({"spacePath":alias}))
        .await
        .unwrap();
    assert_eq!(rows[0]["id"], child_id);
    assert_eq!(rows[0]["path"], json!(child));
    assert_eq!(
        call("read_page", read.clone()).await.unwrap()["body"],
        "First source\n"
    );
    assert_eq!(
        call(
            "read_page",
            json!({"space":first.join("notes"),"path":"note.md"})
        )
        .await
        .unwrap()["body"],
        "First source\n"
    );
    assert_eq!(
        routed(
            &routes,
            "second",
            "read_page",
            json!({"space":other.join("notes"),"path":"note.md"})
        )
        .await
        .unwrap()["body"],
        "Second source\n"
    );
    for window in ["home", "second"] {
        assert!(matches!(
            routes.route_call(window, "read_page", &read),
            Err(RuntimeError::AddressDenied)
        ));
    }
    assert!(matches!(
        call("read_page", json!({"space":child,"path":"../README.md"})).await,
        Err(RuntimeError::AddressDenied)
    ));
    assert_eq!(
        call("get_space_config", json!({"spacePath":child}))
            .await
            .unwrap()["name"],
        "Notes"
    );
    assert!(
        call(
            "list_tree_children",
            json!({"space":child,"parentPath":null})
        )
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["path"] == "note.md")
    );
    assert!(
        matches!(call("get_scope_owner_facts",json!({"space":child,"path":"missing.md"})).await,Err(RuntimeError::Operation { code, .. }) if code=="file_not_found")
    );
    assert!(
        matches!(call("list_tree_children",json!({"space":child,"parentPath":"gone"})).await,Err(RuntimeError::Operation { code, evidence }) if code=="missing" && evidence["path"]=="gone")
    );

    // Both interested clients see the same operation's nonce; the next
    // external write has no own-write nonce and changes the source version.
    let (relay_main, mut notices) = relay(&route);
    let (relay_writer, mut writer_notices) = relay(&writer);
    for (route, receiver) in [(&route, &mut notices), (&writer, &mut writer_notices)] {
        signal(receiver, "runtime:connection", |p| {
            p["status"]["phase"] == "connected"
        })
        .await;
        route
            .set_interest(
                SignalScope::Space {
                    project: alias.to_string_lossy().into_owned(),
                    space: child.to_string_lossy().into_owned(),
                },
                true,
            )
            .await
            .unwrap();
        super::call(
            route,
            "watch_space",
            json!({"space":child,"watchFiles":true}),
        )
        .await;
    }
    // Add a registered child, then address it immediately without waiting on
    // a renderer refresh or the watcher's Space list signal.
    let created_space = call("create_space",json!({"parentPath":alias,"name":"More","icon":"folder","folderName":"more","gitType":"inline"})).await.unwrap();
    assert_eq!(created_space["path"], json!(alias.join("more")));
    assert_eq!(
        call("get_space_config", json!({"spacePath":alias.join("more")}))
            .await
            .unwrap()["name"],
        "More"
    );

    for receiver in [&mut notices, &mut writer_notices] {
        let added = signal(receiver, "space:added", |p| {
            p["spaceId"] == created_space["id"]
        })
        .await;
        assert_eq!(added["spacePath"], json!(alias.join("more")));
        assert_eq!(added["projectPath"], json!(alias));
    }
    let version = call("read_page", read.clone()).await.unwrap()["source_version"].clone();
    let written = call("write_page_body",json!({"space":child,"projectPath":alias,"path":"note.md","content":"Client source\n","sourceVersion":version})).await.unwrap();
    assert_ne!(written["source_version"], version);
    assert!(
        written["write_nonce"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
    );
    for receiver in [&mut notices, &mut writer_notices] {
        let echo = signal(receiver, "file:changed", |p| {
            p["path"] == "note.md" && p["writeNonce"] == written["write_nonce"]
        })
        .await;
        assert_eq!(echo["space"], json!(child));
    }
    fs::write(
        first.join("notes/note.md"),
        "---\ntitle: Note\n---\nExternal source\n",
    )
    .unwrap();
    for receiver in [&mut notices, &mut writer_notices] {
        let external = signal(receiver, "file:changed", |p| {
            p["path"] == "note.md" && p["writeNonce"].is_null()
        })
        .await;
        assert_eq!(external["space"], json!(child));
    }
    let stale_attempt = call("write_page_body",json!({"space":child,"projectPath":alias,"path":"note.md","content":"Must not overwrite\n","sourceVersion":written["source_version"]})).await;
    assert!(
        matches!(stale_attempt,Err(RuntimeError::Operation { code, .. }) if code=="source_stale")
    );
    assert_eq!(
        call("read_page", read.clone()).await.unwrap()["body"],
        "External source\n"
    );

    // Tree and schema operations share the same Space/index. Links resolve
    // through project scope and reflect the original selected alias.
    let collection = call(
        "create_collection",
        json!({"space":child,"parentPath":null,"title":"Tasks","projectPath":alias}),
    )
    .await
    .unwrap();
    let collection_path = collection["path"]
        .as_str()
        .unwrap()
        .strip_suffix("/README.md")
        .unwrap();
    let schema = call("add_schema_column",json!({"space":child,"collectionPath":collection_path,"column":{"name":"Priority","type":"text"},"projectPath":alias})).await.unwrap();
    assert!(
        schema["columns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "Priority")
    );
    let item = call("create_page",json!({"space":child,"parentPath":collection_path,"title":"Fixture task","projectPath":alias})).await.unwrap();
    let item_path = item["path"].as_str().unwrap();
    call("update_page_field",json!({"space":child,"filePath":item_path,"field":"Priority","value":"high","projectPath":alias})).await.unwrap();
    let collection_rows = call(
        "query_collection_items",
        json!({"space":child,"collectionPath":collection_path,"projectPath":alias}),
    )
    .await
    .unwrap();
    assert!(
        collection_rows
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["path"] == item_path && row["meta"]["extra"]["Priority"] == "high")
    );
    let item_name = Path::new(item_path).file_name().unwrap().to_str().unwrap();
    let relation = call(
        "resolve_relation",
        json!({"space":child,"relation":collection_path,"value":item_name,"projectPath":alias}),
    )
    .await
    .unwrap();
    assert_eq!(relation["filePath"], item_path);
    assert!(
        fs::read_to_string(
            first
                .join("notes")
                .join(collection_path)
                .join("schema.yaml")
        )
        .unwrap()
        .contains("Priority")
    );

    // A portable cross-Space relation is interpreted at the same host;
    // its stored target ID is not rewritten to a client key.
    let links = call(
        "create_collection",
        json!({"space":alias,"parentPath":null,"title":"Links","projectPath":alias}),
    )
    .await
    .unwrap();
    let links_path = links["path"]
        .as_str()
        .unwrap()
        .strip_suffix("/README.md")
        .unwrap();
    let linked_schema = call("add_schema_column",json!({"space":alias,"collectionPath":links_path,
        "column":{"name":"Task","type":"relation","relation":collection_path,"relation_scope":{"type":"space","id":child_id},"limit":"one"},
        "projectPath":alias})).await.unwrap();
    assert_eq!(
        linked_schema["columns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "Task")
            .unwrap()["relation_scope"]["id"],
        child_id
    );
    let source_item = call(
        "create_page",
        json!({"space":alias,"parentPath":links_path,"title":"Linked task","projectPath":alias}),
    )
    .await
    .unwrap();
    let source_item_path = source_item["path"].as_str().unwrap();
    call("update_page_field",json!({"space":alias,"filePath":source_item_path,"field":"Task","value":item_name,"projectPath":alias})).await.unwrap();
    assert_eq!(
        call("read_page", json!({"space":alias,"path":source_item_path}))
            .await
            .unwrap()["meta"]["extra"]["Task"],
        item_name
    );

    // A body link and the indexed backlink follow the source's move.
    let item_read = call("read_page", json!({"space":child,"path":item_path}))
        .await
        .unwrap();
    call("write_page_body",json!({"space":child,"path":item_path,"projectPath":alias,"content":"[note](../note.md)\n","sourceVersion":item_read["source_version"]})).await.unwrap();

    call(
        "create_folder",
        json!({"space":child,"parentPath":null,"name":"Folder","projectPath":alias}),
    )
    .await
    .unwrap();
    let moved = call(
        "move_content",
        json!({"space":child,"from":"note.md","toParent":"Folder","projectPath":alias}),
    )
    .await
    .unwrap();
    let new_path = moved["newPath"].as_str().unwrap();
    for receiver in [&mut notices, &mut writer_notices] {
        // Relocation start and finish carry the source, not a global path.
        let started = signal(receiver, "content:relocation", |p| p["phase"] == "started").await;
        assert_eq!(started["space"], json!(child));
        let finished = signal(receiver, "content:relocation", |p| {
            p["phase"] == "finished"
                && p["relocations"].as_array().is_some_and(|rows| {
                    rows.iter()
                        .any(|r| r["from"] == "note.md" && r["to"] == new_path)
                })
        })
        .await;
        assert_eq!(finished["space"], json!(child));
    }
    assert!(!first.join("notes/note.md").exists());
    let linked = call("resolve_doc_link",json!({"projectPath":alias,"sourceSpaceId":child_id,"sourcePath":item_path,"url":format!("../{new_path}")})).await.unwrap();
    assert_eq!(linked["targetSpacePath"], json!(child));
    assert_eq!(linked["targetPath"], new_path);
    let relative = call(
        "make_relative_link",
        json!({"sourceDocPath":child.join(item_path),"targetDocPath":child.join(new_path)}),
    )
    .await
    .unwrap();
    assert!(
        call("read_page", json!({"space":child,"path":item_path}))
            .await
            .unwrap()["body"]
            .as_str()
            .unwrap()
            .contains(relative.as_str().unwrap())
    );
    let backlinks = call(
        "get_backlinks",
        json!({"space":child,"targetPath":new_path,"projectPath":alias}),
    )
    .await
    .unwrap();
    assert!(
        backlinks
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["sourcePath"] == item_path)
    );
    call("reindex_project", json!({"projectPath":alias}))
        .await
        .unwrap();
    let search = call(
        "search_project_pages_by_title",
        json!({"projectPath":alias,"query":"Fixture task"}),
    )
    .await
    .unwrap();
    assert!(
        search["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["spacePath"] == json!(child) && row["path"] == item_path)
    );
    let knowledge = call("get_knowledge_documents",json!({"projectPath":alias,"scope":{"kind":"space","spaceId":child_id},"query":"Fixture task"})).await.unwrap();
    assert!(
        knowledge["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["source"]["spaceId"] == child_id)
    );
    // File mentions intentionally exclude Markdown Pages, which have the
    // separate indexed title search. Exercise a genuine non-Page source.
    fs::write(first.join("notes/note-export.txt"), b"first physical copy").unwrap();
    fs::write(other.join("notes/note-export.txt"), b"second physical copy").unwrap();
    let files = call(
        "search_project_files",
        json!({"projectPath":alias,"query":"note","limit":20}),
    )
    .await
    .unwrap();
    assert!(
        files
            .as_array()
            .unwrap()
            .contains(&json!(child.join("note-export.txt")))
    );
    assert_eq!(
        fs::read(other.join("notes/note.md")).unwrap(),
        other_notes.as_bytes()
    );
    call(
        "delete_content",
        json!({"space":child,"path":item_path,"projectPath":alias}),
    )
    .await
    .unwrap();
    assert!(!first.join("notes").join(item_path).exists());
    call(
        "delete_space",
        json!({"parentPath":alias,"spaceId":created_space["id"],"deleteFiles":true}),
    )
    .await
    .unwrap();
    for receiver in [&mut notices, &mut writer_notices] {
        let removed = signal(receiver, "space:removed", |p| {
            p["spaceId"] == created_space["id"]
        })
        .await;
        assert_eq!(removed["projectPath"], json!(alias));
    }
    assert!(matches!(
        call("get_space_config", json!({"spacePath":alias.join("more")})).await,
        Err(RuntimeError::AddressDenied)
    ));
    call("unwatch_space", json!({"space":child})).await.unwrap();
    routes.detach_window("main");
    // Dropping one renderer must not release the second renderer's lease.
    fs::write(first.join("notes").join(new_path), "Other window\n").unwrap();
    let remaining = signal(&mut writer_notices, "file:changed", |p| {
        p["path"] == new_path && p["writeNonce"].is_null()
    })
    .await;
    assert_eq!(remaining["space"], json!(child));

    // Restart with the unreadable registration present so protected startup
    // verifies `first-copy` and `second-copy` alongside `malformed`'s
    // degraded config-error fallback without opening an operational store.
    process.kill().await.unwrap();
    let _ = process.wait().await;
    routes.detach_window("writer");
    routes.detach_window("second");
    registry::add(&config, "malformed", malformed.to_str().unwrap()).unwrap();
    let mut process = installed.spawn();
    let host = tokio::time::timeout(Duration::from_secs(10), async {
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
    let bad_address = host.address("malformed".into());
    let local::RegisteredLocalOpening::ConfigUnreadable { project } = routes
        .open_local_registered_project("main", host, bad_address.clone(), true)
        .await
        .unwrap()
    else {
        panic!("degraded selection expected")
    };
    assert_eq!(
        project.config_unreadable,
        Some(svode_core::space_config::Unreadable::NotJson)
    );
    assert!(routes.window("main").is_none() && route.live().is_err());
    let exact_error: RuntimeError = svode_runtime::error::AppError::from(
        svode_core::space_config::SpaceConfigError::Unreadable(
            svode_core::space_config::Unreadable::NotJson,
        ),
    )
    .into();
    let bad_params = json!({"spacePath":malformed});
    assert_eq!(
        serde_json::to_value(
            routes
                .route_call("main", "get_space_config", &bad_params)
                .err()
                .unwrap()
        )
        .unwrap(),
        serde_json::to_value(&exact_error).unwrap()
    );
    for (operation, params) in [
        ("list_spaces", bad_params.clone()),
        ("get_knowledge_documents", json!({"projectPath":malformed})),
        ("reindex_project", json!({"projectPath":malformed})),
        (
            "project_path_exists",
            json!({"projectPath":malformed,"path":malformed.join("notes/note.md")}),
        ),
    ] {
        assert_eq!(
            serde_json::to_value(
                routes
                    .saved_local_search_path("main", operation, &params, None)
                    .unwrap_err()
            )
            .unwrap(),
            serde_json::to_value(&exact_error).unwrap()
        );
    }
    assert!(matches!(
        routes.route_call("main", "read_page", &read),
        Err(RuntimeError::AddressDenied)
    ));
    assert!(!malformed.join(".svode/index.db").exists());
    let last = registry::find(&config, "malformed")
        .unwrap()
        .unwrap()
        .last_opened;
    assert!(matches!(
        routes
            .recheck_local_registered_project("main", routes.local_host(JoinOnly).await.unwrap())
            .await
            .unwrap(),
        local::RegisteredLocalOpening::ConfigUnreadable { .. }
    ));
    assert_eq!(
        registry::find(&config, "malformed")
            .unwrap()
            .unwrap()
            .last_opened,
        last
    );
    assert_eq!(
        fs::read(malformed.join(".svode/config.json")).unwrap(),
        b"{"
    );
    // A registration with the same ID but a different path must not be
    // substituted during recheck, even if that path is a valid copy.
    let original_registry = registry::read(&config).unwrap();
    let mut retargeted = original_registry.clone();
    retargeted
        .spaces
        .iter_mut()
        .find(|row| row.id == "malformed")
        .unwrap()
        .path = other.to_string_lossy().into_owned();
    registry::write(&config, &retargeted).unwrap();
    assert!(matches!(
        routes
            .recheck_local_registered_project("main", routes.local_host(JoinOnly).await.unwrap())
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(routes.window("main").is_none());
    registry::write(&config, &original_registry).unwrap();
    fs::write(malformed.join(".svode/config.json"), valid).unwrap();
    routes
        .local_host(JoinOnly)
        .await
        .unwrap()
        .recheck_projects()
        .await
        .unwrap();
    let local::RegisteredLocalOpening::Opened {
        route: recovered,
        project,
    } = routes
        .recheck_local_registered_project("main", routes.local_host(JoinOnly).await.unwrap())
        .await
        .unwrap()
    else {
        panic!("exact repair must hydrate")
    };
    assert_eq!(recovered.address, bad_address);
    assert_eq!(project.path, malformed.to_str().unwrap());
    assert_eq!(
        registry::find(&config, "malformed")
            .unwrap()
            .unwrap()
            .last_opened,
        last
    );
    assert!(!routes.local_degraded.lock().unwrap().contains_key("main"));
    assert_eq!(
        routed(
            &routes,
            "main",
            "read_page",
            json!({"space":malformed.join("notes"),"path":"note.md"})
        )
        .await
        .unwrap()["body"],
        "Degraded source\n"
    );

    // Re-open `second` on the restarted host so the kill below proves its live
    // prepared route goes unavailable with the host even on the same disk.
    let local::RegisteredLocalOpening::Opened { route: second, .. } = routes
        .open_local_registered_project(
            "second",
            routes.local_host(JoinOnly).await.unwrap(),
            second.address.clone(),
            false,
        )
        .await
        .unwrap()
    else {
        panic!("second registered project must hydrate after restart");
    };
    process.kill().await.unwrap();
    assert!(matches!(
        routed(
            &routes,
            "second",
            "read_page",
            json!({"space":other.join("notes"),"path":"note.md"})
        )
        .await,
        Err(RuntimeError::RuntimeUnavailable)
    ));
    assert_eq!(
        fs::read(other.join("notes/note.md")).unwrap(),
        other_notes.as_bytes()
    );
    writer.close();
    second.close();
    recovered.close();
    relay_main.abort();
    relay_writer.abort();
}
