use super::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use svode_runtime::channel::{ClientClass, ClientHello, SUPPORTED_GENERATIONS, SignalNotification};
use svode_runtime::framing::{Frame, read_frame, write_frame};
use tokio::io::DuplexStream;
use tokio::sync::Notify;

fn test_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!(
        "00000000-0000-0000-0000-{:012x}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

struct ServedCopy {
    address: ProjectAddress,
    root: PathBuf,
    instance: Mutex<String>,
    collection_caps: AtomicBool,
    structure_caps: AtomicBool,
    created: Mutex<Option<(Value, Value)>>,
    file: Mutex<(String, usize)>,
    tree: &'static str,
    reading: Notify,
    respond: Notify,
}

impl ServedCopy {
    fn new(root: &Path, tree: &'static str, body: &str) -> Arc<Self> {
        Arc::new(Self {
            address: serde_json::from_value(json!({
                "machineId": test_id(),
                "projectId": "same/record"
            }))
            .unwrap(),
            root: root.to_owned(),
            instance: Mutex::new(test_id()),
            collection_caps: AtomicBool::new(false),
            structure_caps: AtomicBool::new(false),
            created: Mutex::new(None),
            file: Mutex::new((body.into(), 1)),
            tree,
            reading: Notify::new(),
            respond: Notify::new(),
        })
    }

    fn connector(self: &Arc<Self>) -> copy::CopyConnector {
        let copy = self.clone();
        Arc::new(move || {
            let copy = copy.clone();
            Box::pin(async move {
                let (client, server) = tokio::io::duplex(8192);
                tokio::spawn(async move { copy.serve(server).await });
                ChannelClient::connect(
                    client,
                    ClientHello {
                        client_class: ClientClass::Desktop,
                        build: "two-copies".into(),
                        generations: SUPPORTED_GENERATIONS,
                    },
                )
                .await
                .map_err(Into::into)
            })
        })
    }

    async fn serve(&self, mut channel: DuplexStream) {
        let instance_id = self.instance.lock().unwrap().clone();
        let Some(Frame::Json(hello)) = read_frame(&mut channel).await.unwrap() else {
            panic!("expected hello");
        };
        assert_eq!(hello["type"], "hello");
        let mut capabilities = vec![Capability::ProjectDetails, Capability::Pages];
        if self.collection_caps.load(Ordering::Relaxed) {
            capabilities.extend([
                Capability::Collections,
                Capability::Attachments,
                Capability::AppManifest,
            ]);
        }
        if self.structure_caps.load(Ordering::Relaxed) {
            capabilities.extend([Capability::Spaces, Capability::Index]);
        }
        let welcome = json!({
            "type": "welcome", "generation": 1, "build": "test",
            "machine": { "id": self.address.machine_id, "name": "Copy" },
            "instanceId": instance_id,
            "capabilities": capabilities,
            "projection": "interface",
            "caller": {"participantId": test_id(), "deviceId": test_id()}
        });
        assert!(send(&mut channel, welcome).await);
        while let Ok(Some(Frame::Json(request))) = read_frame(&mut channel).await {
            if request["type"] == "cancel" {
                continue;
            }
            let address = &request["address"];
            assert_eq!(address["project"], json!(self.address));
            let operation = request.get("operation").unwrap_or(&request["type"]);
            let params = request.get("params").unwrap_or(&Value::Null);
            if (operation == "create_page" || operation == "create_template")
                && request["type"] == "request"
            {
                let mut created = self.created.lock().unwrap();
                assert!(created.is_none(), "creation was sent again");
                *created = Some((
                    request["key"].clone(),
                    if operation == "create_page" {
                        json!({ "path": "Created.md" })
                    } else {
                        json!("Tasks/.templates/Preset.md")
                    },
                ));
                // Accept the create and lose the response before the client reads it.
                return;
            }
            let value = match operation.as_str().unwrap() {
                "create_page" | "create_template" if request["type"] == "operation_outcome" => {
                    let created = self.created.lock().unwrap();
                    let (key, value) = created.as_ref().expect("an accepted create");
                    assert_eq!(&request["key"], key);
                    json!({ "status": "completed", "value": value })
                }
                "interest" | "watch_space" => Value::Null,
                "list_spaces" => json!([{
                    "id": "same/child:space",
                    "name": "Notes",
                    "icon": "",
                    "description": "",
                    "path": self.root,
                    "relativePath": "host-child",
                    "status": "ready",
                    "hasSpaces": false
                }]),
                "search_project_pages_by_title" => {
                    assert_eq!(params["scope"]["spaceId"], "same/child:space");
                    json!({"items":[{"id":"same-page","spaceId":"same/child:space","spacePath": self.root.join("host-child"),"path":"Plan.md","title":self.tree}],"indexedSpaces":1,"totalSpaces":1})
                }
                "search_project_files" => json!(["host-child/Brief.pdf", "Project.txt"]),
                "get_knowledge_documents" => {
                    assert_eq!(params["scope"]["spaceId"], "same/child:space");
                    json!({"nodes":[{"id":"node","source":{"spaceId":"same/child:space","path":"Plan.md"}}],
                         "edges":[{"sourceId":"node","targetId":"root","source":{"spaceId":"same/child:space"},"target":{"spaceId":null}}],
                         "searchItems":[{"nodeId":"node","source":{"spaceId":"same/child:space"}}],
                         "freshness":[{"spaceId":"same/child:space"}]})
                }
                "make_relative_link" => {
                    assert_eq!(params["sourceDocPath"], "host-child/Plan.md");
                    assert_eq!(params["targetDocPath"], "README.md");
                    json!("../README.md")
                }
                "resolve_doc_link" => {
                    assert_eq!(params["sourceSpaceId"], "same/child:space");
                    json!({"targetSpaceId":null,"targetSpacePath":self.root,"targetPath":"README.md","exists":true,"status":"ready"})
                }
                "project_path_exists" => {
                    assert_eq!(params["path"], "host-child/Plan.md");
                    json!(true)
                }
                "get_space_config" => json!({ "name": "Remote copy" }),
                "get_collection_schema" | "add_schema_column" => {
                    if operation == "add_schema_column" {
                        assert_eq!(params["column"]["relation_scope"]["id"], "same/child:space");
                    }
                    json!({"columns":[{"name":"Relation","type":"relation","relation_scope":{"type":"space","id":"same/child:space"},"relation":"Tasks"}]})
                }
                "change_schema_type" => {
                    assert_eq!(
                        params["conversionStrategy"]["relation_scope"]["id"],
                        "same/child:space"
                    );
                    json!({"schema":{"columns":[{"name":"Relation","type":"relation","relation_scope":{"type":"space","id":"same/child:space"},"relation":"Tasks"}]},"warnings":[]})
                }
                "query_collection_items" => {
                    assert_eq!(address["spaceId"], "same/child:space");
                    assert_eq!(params, &json!({"collectionPath": "Tasks"}));
                    json!([{"path": "Tasks/Entry.md", "meta": {"title": self.tree}}])
                }
                "attachments_list" => {
                    assert_eq!(address["scope"], "project");
                    assert_eq!(params["spaceId"], "same/child:space");
                    json!({
                        "generation": "fixture",
                        "owner": {"projectPath": self.root,
                            "spacePath": self.root.join("host-child"),
                            "repositoryPath": self.root.join("host-child"),
                            "spaceId": "same/child:space", "ownerPath":"."},
                        "items": [{"path":"Brief.pdf", "key":"document:Brief.pdf"}], "diagnostics":[]
                    })
                }
                "app_manifest_metadata" => {
                    assert_eq!(params["spaceId"], "same/child:space");
                    json!({"status":"metadata","runtimeType":"process","ownerDirectory":"."})
                }
                "list_tree_children" => json!([{ "path": "Plan.md", "title": self.tree }]),
                "read_page" => {
                    assert_eq!(address["spaceId"], "same/child:space");
                    if params["path"] == "late.md" {
                        self.reading.notify_one();
                        self.respond.notified().await;
                    } else {
                        assert_eq!(params["path"], "Plan.md");
                    }
                    let file = self.file.lock().unwrap();
                    json!({ "body": file.0, "source_version": file.1.to_string() })
                }
                "write_page_body" => {
                    assert_eq!(address["spaceId"], "same/child:space");
                    assert_eq!(params["path"], "Plan.md");
                    let mut file = self.file.lock().unwrap();
                    assert_eq!(params["sourceVersion"], file.1.to_string());
                    file.0 = params["content"].as_str().unwrap().to_owned();
                    file.1 += 1;
                    json!({
                        "source_version": file.1.to_string(),
                        "modified_sources": [{"spaceId": "same/child:space", "path": "Changed.md"}]
                    })
                }
                name => panic!("unexpected operation {name}"),
            };
            let reply = json!({
                "type": "reply", "id": request["id"], "instance_id": instance_id,
                "outcome": {"status": "ok", "value": value}
            });
            if !send(&mut channel, reply).await {
                break;
            }
            if operation == "watch_space" {
                let signal = json!({
                    "type": "signal",
                    "event": {
                        "kind": "changed",
                        "address": address,
                        "name": "file:changed",
                        "evidence": {"path": "Plan.md"}
                    }
                });
                if !send(&mut channel, signal).await {
                    break;
                }
            }
        }
    }
}

async fn send(channel: &mut DuplexStream, value: Value) -> bool {
    write_frame(channel, &Frame::Json(value.as_object().unwrap().clone()))
        .await
        .is_ok()
}

async fn choose(routes: &RemoteRoutes, key: &str) -> Arc<RemoteProject> {
    let copy = routes.project_copy(key).unwrap();
    assert_eq!(copy.config().await.unwrap().name, "Remote copy");
    routes.bind("window", copy.clone());
    copy
}

async fn project_call(routes: &RemoteRoutes, operation: &str, params: Value) -> Value {
    let route = routes
        .route_call("window", operation, &params)
        .unwrap()
        .unwrap();
    let reply = route.call(operation, params, None).await.unwrap();
    assert!(routes.current("window", &route));
    reply
}

async fn child_key(routes: &RemoteRoutes, project: &str) -> String {
    let rows = project_call(routes, "list_spaces", json!({ "spacePath": project })).await;
    let child = rows[0]["path"].as_str().unwrap();
    assert_eq!(rows[0]["id"], child);
    assert!(crate::runtime::copy_address::is_remote_key(child));
    assert_ne!(child, project);
    child.to_owned()
}

#[tokio::test]
async fn two_machines_with_identical_projects_never_share_addresses_or_the_client_disk() {
    tokio::time::timeout(Duration::from_secs(5), exercise_two_copies())
        .await
        .expect("controlled copies finish before the test deadline");
}

async fn exercise_two_copies() {
    let local = tempfile::tempdir().unwrap();
    let page = local.path().join("Plan.md");
    fs::write(&page, "Local source").unwrap();

    let a = ServedCopy::new(local.path(), "Plan A", "Source A");
    let b = ServedCopy::new(local.path(), "Plan B", "Source B");
    let routes = RemoteRoutes::default();
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    assert_ne!(key_a, key_b);
    let route_a = choose(&routes, &key_a).await;
    assert!(
        routes
            .admit_copy_session("workspace", route_a.copy_session().unwrap())
            .is_err()
    );
    // A bound copy is admissible only to the window that owns this exact opening.
    assert!(
        routes
            .admit_copy_session("window", route_a.copy_session().unwrap())
            .is_ok()
    );
    let space_a = child_key(&routes, &key_a).await;
    let tree = |space: &str| json!({ "space": space, "parentPath": null });
    let read = |space: &str| json!({ "space": space, "path": "Plan.md" });

    assert_eq!(
        project_call(&routes, "list_tree_children", tree(&space_a)).await[0]["title"],
        "Plan A"
    );
    let snapshot = project_call(&routes, "read_page", read(&space_a)).await;
    assert_eq!(snapshot["body"], "Source A");
    assert_eq!(snapshot["source_version"], "1");
    let saved = project_call(
        &routes,
        "write_page_body",
        json!({
            "space": space_a, "projectPath": key_a, "path": "Plan.md", "content": "Saved A",
            "sourceVersion": snapshot["source_version"]
        }),
    )
    .await;
    assert_eq!(saved["source_version"], "2");
    assert_eq!(saved["modified_sources"][0]["spaceId"], space_a);

    project_call(
        &routes,
        "watch_space",
        json!({ "space": space_a, "watchFiles": true }),
    )
    .await;
    let client_a = route_a.connect(None).await.unwrap();
    let signal_a = client_a.next_signal().await.unwrap();
    let old = route_a.clone();
    let late = tokio::spawn(async move {
        old.call(
            "read_page",
            json!({ "space": space_a, "path": "late.md" }),
            None,
        )
        .await
    });
    a.reading.notified().await;
    let route_b = choose(&routes, &key_b).await;
    assert!(
        routes
            .admit_copy_session("window", route_a.copy_session().unwrap())
            .is_err()
    );
    assert!(
        routes
            .admit_copy_session("window", route_b.copy_session().unwrap())
            .is_ok()
    );
    a.respond.notify_one();
    assert!(matches!(
        late.await.unwrap(),
        Err(RuntimeError::RuntimeUnavailable)
    ));

    let space_b = child_key(&routes, &key_b).await;
    let space_a = space_key(&a.address, "same/child:space");
    assert_ne!(space_a, space_b);
    assert_eq!(
        project_call(&routes, "list_tree_children", tree(&space_b)).await[0]["title"],
        "Plan B"
    );
    assert_eq!(
        project_call(&routes, "read_page", read(&space_b)).await["body"],
        "Source B"
    );

    let queued = route_a.translate(&client_a, signal_a).await.unwrap();
    assert_eq!(queued["payload"]["space"], space_a);
    let delivered = Mutex::new(false);
    routes.with_current("window", &route_a, || *delivered.lock().unwrap() = true);
    assert!(!*delivered.lock().unwrap());
    assert!(!routes.release_project("same/record"));
    assert!(routes.current("window", &route_b));
    assert!(matches!(
        routes.route_call("window", "read_page", &read(&space_a)),
        Err(RuntimeError::CapabilityUnavailable)
    ));
    assert!(matches!(
        routes.route_call("window", "read_page", &read(local.path().to_str().unwrap())),
        Err(RuntimeError::CapabilityUnavailable)
    ));

    project_call(
        &routes,
        "watch_space",
        json!({ "space": space_b, "watchFiles": true }),
    )
    .await;
    let client_b = route_b.connect(None).await.unwrap();
    let queued = route_b
        .translate(&client_b, client_b.next_signal().await.unwrap())
        .await
        .unwrap();
    assert_eq!(queued["payload"]["space"], space_b);

    let path_probe = json!({
        "projectPath": key_b,
        "path": page,
    });
    let routed_probe = routes
        .route_call("window", "project_path_exists", &path_probe)
        .unwrap()
        .unwrap();
    assert!(matches!(
        routed_probe
            .call("project_path_exists", path_probe, None)
            .await,
        Err(RuntimeError::CapabilityUnavailable)
    ));

    let reopened = choose(&routes, &key_a).await;
    assert_ne!(reopened.copy_session(), route_a.copy_session());
    assert_eq!(child_key(&routes, &key_a).await, space_a);
    let snapshot = project_call(&routes, "read_page", read(&space_a)).await;
    assert_eq!(snapshot["body"], "Saved A");
    assert_eq!(snapshot["source_version"], "2");
    assert_eq!(fs::read_to_string(page).unwrap(), "Local source");
}

#[tokio::test]
async fn external_window_checks_an_accepted_create_after_a_lost_reply() {
    tokio::time::timeout(Duration::from_secs(5), exercise_lost_creation())
        .await
        .expect("the managed channel recovers before the test deadline");
}

async fn exercise_lost_creation() {
    let local = tempfile::tempdir().unwrap();
    let copy = ServedCopy::new(local.path(), "Plan", "Source");
    let routes = RemoteRoutes::default();
    let key = routes.prepare_copy(copy.address.clone(), copy.connector());
    let route = choose(&routes, &key).await;
    let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
    let relay = {
        let route = route.clone();
        tokio::spawn(async move {
            route
                .relay_signals(|notice| {
                    let _ = send.send(notice);
                })
                .await
        })
    };
    let connected = recv.recv().await.unwrap();
    assert_eq!(connected["payload"]["projectPath"], key);
    assert_eq!(connected["payload"]["status"]["phase"], "connected");
    let create = json!({
        "space": key, "projectPath": key, "parentPath": null, "title": "Created"
    });
    let Err(RuntimeError::CreationOutcomeUnknown { key: operation_key }) =
        route.call("create_page", create.clone(), None).await
    else {
        panic!("the accepted create must be checked by key");
    };
    let reconnecting = recv.recv().await.unwrap();
    assert_eq!(reconnecting["payload"]["status"]["phase"], "reconnecting");
    assert_eq!(
        route
            .check_page_creation(create.clone(), operation_key)
            .await
            .unwrap()["path"],
        "Created.md"
    );
    assert_eq!(
        route.connection_status(&key).unwrap()["machineName"],
        "Copy"
    );
    *copy.instance.lock().unwrap() = test_id();
    route.connect(None).await.unwrap().disconnect();
    loop {
        let notice = recv.recv().await.unwrap();
        if notice["name"] == "runtime:connection"
            && notice["payload"]["status"]["phase"] == "restarted"
        {
            break;
        }
    }
    assert!(matches!(
        route.check_page_creation(create, operation_key).await,
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    relay.abort();
}

#[tokio::test]
async fn the_prepared_dialog_channel_transfers_once_and_cancellation_discards_unopened_channels() {
    let fixture = tempfile::tempdir().unwrap();
    let copy = ServedCopy::new(fixture.path(), "remote", "body");
    let routes = RemoteRoutes::default();
    let first = (copy.connector())().await.unwrap();
    let (key, lease) =
        routes.prepare_authenticated_copy(copy.address.clone(), first, copy.connector());
    let selected = routes.project_copy(&key).unwrap();
    assert_eq!(selected.config().await.unwrap().name, "Remote copy");
    tokio::time::timeout(Duration::from_secs(1), lease.taken())
        .await
        .unwrap();
    drop(lease);
    assert_eq!(selected.config().await.unwrap().name, "Remote copy");
    selected.close();

    let second = (copy.connector())().await.unwrap();
    let (key, lease) =
        routes.prepare_authenticated_copy(copy.address.clone(), second, copy.connector());
    drop(lease);
    assert!(routes.project_copy(&key).unwrap().config().await.is_err());
}

#[tokio::test]
async fn blocked_background_login_waits_for_an_explicit_channel_and_restores_the_same_copy() {
    tokio::time::timeout(Duration::from_secs(5), async {
        use super::super::status::{ConnectionFailure, ConnectionPhase};
        let local = tempfile::tempdir().unwrap();
        let copy = ServedCopy::new(local.path(), "Plan", "Source");
        let first = (copy.connector())().await.unwrap();
        let attempts = Arc::new(AtomicU64::new(0));
        let blocked = {
            let attempts = attempts.clone();
            Arc::new(move || {
                attempts.fetch_add(1, Ordering::SeqCst);
                Box::pin(std::future::ready(Err(ConnectionFailure::ssh(
                    ConnectionPhase::NeedsLogin,
                    "Permission denied (publickey,password)".into(),
                )))) as _
            })
        };
        let routes = RemoteRoutes::default();
        let (key, lease) = routes.prepare_authenticated_copy(copy.address.clone(), first, blocked);
        let route = choose(&routes, &key).await;
        lease.taken().await;
        drop(lease);
        let session = route.copy_session();
        let space = child_key(&routes, &key).await;
        route
            .call(
                "watch_space",
                json!({"space": space, "watchFiles": true}),
                None,
            )
            .await
            .unwrap();

        let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
        let relay = {
            let route = route.clone();
            tokio::spawn(async move {
                route
                    .relay_signals(|notice| {
                        let _ = send.send(notice);
                    })
                    .await
            })
        };
        let notice = recv.recv().await.unwrap();
        assert_eq!(notice["payload"]["status"]["phase"], "connected");
        route.connect(None).await.unwrap().disconnect();
        loop {
            let notice = recv.recv().await.unwrap();
            if notice["name"] == "runtime:connection"
                && notice["payload"]["status"]["phase"] == "needsLogin"
            {
                assert!(
                    notice["payload"]["status"]["diagnostic"]
                        .as_str()
                        .unwrap()
                        .contains("Permission denied")
                );
                break;
            }
        }
        for _ in 0..5 {
            assert!(route.connect(None).await.is_err());
            assert!(route.retry_connection().await.is_err());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Another machine's reply is not allowed to replace this copy.
        let other = ServedCopy::new(local.path(), "Other", "Other");
        assert!(matches!(
            route
                .restore_channel((other.connector())().await.unwrap())
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        *copy.instance.lock().unwrap() = test_id();
        route
            .restore_channel((copy.connector())().await.unwrap())
            .await
            .unwrap();
        assert!(routes.current("window", &route));
        assert_eq!(route.copy_session(), session);
        let mut restarted = false;
        let mut refreshed = false;
        while !(restarted && refreshed) {
            let notice = recv.recv().await.unwrap();
            if notice["name"] == "runtime:connection"
                && notice["payload"]["status"]["phase"] == "restarted"
            {
                restarted = true;
            }
            if notice["name"] == "runtime:refresh" {
                assert_eq!(notice["payload"]["projectPath"], key);
                assert!(
                    notice["payload"]["spaces"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(space))
                );
                refreshed = true;
            }
        }
        assert!(route.state.lock().await.watches.contains_key(&space));
        route.close();
        assert!(route.connect(None).await.is_err());
        relay.abort();
    })
    .await
    .expect("blocked login and explicit recovery finish");
}

#[tokio::test]
async fn collection_metadata_routes_to_the_copy_and_creation_outcome_is_read_only() {
    let fixture = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(fixture.path(), "A", "Body A");
    let b = ServedCopy::new(fixture.path(), "B", "Body B");
    a.collection_caps.store(true, Ordering::Relaxed);
    b.collection_caps.store(true, Ordering::Relaxed);
    let routes = RemoteRoutes::default();
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    let route = choose(&routes, &key_a).await;
    let space_a = child_key(&routes, &key_a).await;
    let space_b = space_key(&b.address, "same/child:space");
    let rows = route
        .call(
            "query_collection_items",
            json!({"space":space_a,"projectPath":key_a,"collectionPath":"Tasks"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(rows[0]["meta"]["title"], "A");
    let schema = route
        .call(
            "get_collection_schema",
            json!({"space":space_a,"collectionPath":"Tasks"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(schema["columns"][0]["relation_scope"]["id"], space_a);
    let column = schema["columns"][0].clone();
    let written = route
        .call(
            "add_schema_column",
            json!({"space":space_a,"projectPath":key_a,"collectionPath":"Tasks","column":column}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(written["columns"][0]["relation_scope"]["id"], space_a);
    let converted = route
        .call("change_schema_type", json!({
            "space":space_a,"projectPath":key_a,"collectionPath":"Tasks",
            "columnName":"Relation","newType":"relation",
            "conversionStrategy":{"relation":"Tasks","relation_scope":{"type":"space","id":space_a}}
        }), None).await.unwrap();
    assert_eq!(
        converted["schema"]["columns"][0]["relation_scope"]["id"],
        space_a
    );
    assert!(matches!(
        route
            .call(
                "add_schema_column",
                json!({
                    "space":space_a,"projectPath":key_a,"collectionPath":"Tasks",
                    "column":{"name":"Foreign","type":"relation","relation":"Tasks",
                        "relation_scope":{"type":"space","id":space_b}}
                }),
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let args = json!({"projectPath":key_a, "spaceId":space_a, "ownerPath":"."});
    let snapshot = route
        .call("attachments_list", args.clone(), None)
        .await
        .unwrap();
    assert_eq!(snapshot["owner"]["projectPath"], key_a);
    assert_eq!(snapshot["owner"]["spacePath"], space_a);
    assert_eq!(snapshot["owner"]["repositoryPath"], space_a);
    assert_eq!(snapshot["owner"]["spaceId"], space_a);
    assert_eq!(snapshot["items"][0]["path"], "Brief.pdf");
    let metadata = route
        .call("app_manifest_metadata", args.clone(), None)
        .await
        .unwrap();
    assert_eq!(metadata["status"], "metadata");
    assert!(matches!(
        route
            .call(
                "attachments_list",
                json!({"projectPath":key_a,"spaceId":space_b}),
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let client = route.connect(None).await.unwrap();
    let signal = SignalNotification::Changed {
        address: RequestAddress::Space {
            project: a.address.clone(),
            space_id: Some("same/child:space".into()),
        },
        name: "attachments:invalidated".into(),
        evidence: json!({"ownerPath": ".", "generation": 1, "changes": [{"path":"Brief.pdf","kind":"binary"}]}),
    };
    let translated = route.translate(&client, signal).await.unwrap();
    assert_eq!(translated["payload"]["projectPath"], key_a);
    assert_eq!(translated["payload"]["spacePath"], space_a);
    let create = json!({"space":space_a,"projectPath":key_a,"collectionPath":"Tasks","title":"Preset","kind":"leaf"});
    let Err(RuntimeError::CreationOutcomeUnknown { key }) =
        route.call("create_template", create.clone(), None).await
    else {
        panic!("lost accepted template reply")
    };
    assert_eq!(
        route
            .check_collection_creation("create_template", create, key)
            .await
            .unwrap(),
        "Tasks/.templates/Preset.md"
    );
    let route = choose(&routes, &key_b).await;
    let rows = route
        .call(
            "query_collection_items",
            json!({"space":space_b,"projectPath":key_b,"collectionPath":"Tasks"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(rows[0]["meta"]["title"], "B");
}

#[tokio::test]
async fn structure_and_index_issued_keys_translate_without_using_client_disk() {
    let fixture = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(&fixture.path().join("host-a"), "A", "Body A");
    let b = ServedCopy::new(&fixture.path().join("host-b"), "B", "Body B");
    a.structure_caps.store(true, Ordering::Relaxed);
    let routes = RemoteRoutes::default();
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    let route = choose(&routes, &key_a).await;
    let space = child_key(&routes, &key_a).await;
    let foreign_space = space_key(&b.address, "same/child:space");
    let search = route
        .call(
            "search_project_pages_by_title",
            json!({
                "projectPath":key_a,"query":"Plan","scope":{"kind":"space","spaceId":space}
            }),
            None,
        )
        .await
        .unwrap();
    assert_eq!(search["items"][0]["spacePath"], space);
    assert_eq!(search["items"][0]["spaceId"], space);
    assert_eq!(search["items"][0]["title"], "A");
    let knowledge = route
        .call(
            "get_knowledge_documents",
            json!({
                "projectPath":key_a,"scope":{"kind":"space","spaceId":space}
            }),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        knowledge["edges"][0]["sourceId"],
        knowledge["nodes"][0]["id"]
    );
    assert_eq!(
        knowledge["searchItems"][0]["nodeId"],
        knowledge["nodes"][0]["id"]
    );
    assert_eq!(knowledge["nodes"][0]["source"]["spaceId"], space);
    assert_eq!(knowledge["freshness"][0]["spaceId"], space);
    let files = route
        .call(
            "search_project_files",
            json!({"projectPath":key_a,"query":"Brief","limit":10}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(files[0], format!("{space}/Brief.pdf"));
    assert_eq!(files[1], format!("{key_a}/Project.txt"));
    let link = route.call("make_relative_link", json!({
        "sourceDocPath":format!("{space}/Plan.md"),"targetDocPath":format!("{key_a}/README.md")
    }), None).await.unwrap();
    assert_eq!(link, "../README.md");
    let resolved = route
        .call(
            "resolve_doc_link",
            json!({
                "projectPath":key_a,"sourceSpaceId":space,"sourcePath":"Plan.md","url":link
            }),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resolved["targetSpacePath"], key_a);
    assert!(
        route
            .call(
                "project_path_exists",
                json!({
                    "projectPath":key_a,"path":format!("{space}/Plan.md")
                }),
                None
            )
            .await
            .unwrap()
            .as_bool()
            .unwrap()
    );
    for path in [
        format!("{foreign_space}/Plan.md"),
        format!("{space}/../other"),
        fixture.path().display().to_string(),
    ] {
        assert!(matches!(
            route
                .call(
                    "project_path_exists",
                    json!({
                        "projectPath":key_a, "path":path
                    }),
                    None
                )
                .await,
            Err(RuntimeError::AddressDenied)
        ));
    }
    assert!(matches!(route.call("search_project_pages_by_title", json!({
        "projectPath":key_a,"query":"Plan","scope":{"kind":"space","spaceId":foreign_space}
    }), None).await, Err(RuntimeError::AddressDenied)));
    // Old host has Pages but no Index: never fall back to the client filesystem.
    let other = choose(&routes, &key_b).await;
    assert!(matches!(
        other
            .call(
                "search_project_files",
                json!({
                    "projectPath":key_b,"query":"Brief","limit":10
                }),
                None
            )
            .await,
        Err(RuntimeError::CapabilityUnavailable)
    ));
    assert!(!a.root.exists());
    assert!(!b.root.exists());
}
