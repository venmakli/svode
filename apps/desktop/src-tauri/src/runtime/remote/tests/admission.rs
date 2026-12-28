use super::*;
use svode_protocol::framing::Frame;
use svode_runtime::framing::{read_frame, write_frame};
use svode_runtime::local::{LocalChannel, LocalListener, LocalStart, start_or_connect};

async fn send(channel: &mut LocalChannel, message: Value) {
    let Value::Object(fields) = message else {
        panic!()
    };
    write_frame(channel, &Frame::Json(fields)).await.unwrap();
}

/// Check every frame after welcome, including the absence of requests before
/// disconnect when this connection cannot serve a project window.
async fn serve(
    listener: &LocalListener,
    host: &RuntimeHost,
    capabilities: &[Capability],
    expected: &[&str],
) {
    let mut channel = accept_requests(listener, host, capabilities, expected).await;
    assert_eq!(read_frame(&mut channel).await.unwrap(), None);
}

async fn accept_requests(
    listener: &LocalListener,
    host: &RuntimeHost,
    capabilities: &[Capability],
    expected: &[&str],
) -> LocalChannel {
    let (mut channel, _) = listener.accept().await.unwrap();
    let Some(Frame::Json(hello)) = read_frame(&mut channel).await.unwrap() else {
        panic!()
    };
    assert_eq!(hello["type"], "hello");
    let identity = host.identity();
    send(
        &mut channel,
        json!({
            "type": "welcome", "generation": 1, "build": "test",
            "machine": identity.machine, "instanceId": identity.instance_id,
            "capabilities": capabilities, "projection": "interface", "caller": identity.owner()
        }),
    )
    .await;
    for &name in expected {
        let Some(Frame::Json(request)) = read_frame(&mut channel).await.unwrap() else {
            panic!()
        };
        let operation = request.get("operation").unwrap_or(&request["type"]);
        assert_eq!(operation, name);
        let value = match name {
            "list_spaces" => json!([]),
            "git_auto_version" => json!({"repository":"./", "state":"cleared"}),
            "agent_sessions_hold_catalog" => json!(3),
            "read_page" => json!({"body": "Served page"}),
            "interest" | "watch_space" => Value::Null,
            _ => panic!("unexpected request {name}"),
        };
        send(
            &mut channel,
            json!({
                "type": "reply", "id": request["id"], "instance_id": identity.instance_id,
                "outcome": {"status": "ok", "value": value}
            }),
        )
        .await;
    }
    channel
}

#[tokio::test]
async fn auto_version_read_is_negotiated_on_each_git_connection() {
    let dir = tempfile::Builder::new()
        .prefix("sv-git-")
        .tempdir_in("/tmp")
        .unwrap();
    let host = Arc::new(RuntimeHost::open(dir.path()).unwrap());
    let LocalStart::Serve(listener) = start_or_connect(host.clone()).await.unwrap() else {
        panic!()
    };
    let root = dir.path().join("project");
    fs::create_dir(&root).unwrap();
    let _claim = listener.owner().claim_project(&root).unwrap();
    let route = Arc::new(RemoteProject::local(
        root.clone(),
        root.canonicalize().unwrap(),
        host.local_project_address("project".into()),
        Arc::new(LocalControl::new(dir.path(), "test")),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        for supported in [false, true, false] {
            let mut capabilities = vec![
                Capability::ProjectDetails,
                Capability::Pages,
                Capability::Git,
            ];
            let mut requests = vec!["interest", "interest", "list_spaces"];
            if supported {
                capabilities.push(Capability::GitAutoVersion);
                requests.push("git_auto_version");
            }
            let window = async {
                route.state.lock().await.session.recovery.retry_now(false);
                let result = call(&route, "git_auto_version", json!({"spacePath":root})).await;
                if supported {
                    assert_eq!(result, json!({"repository":root, "state":"cleared"}));
                } else {
                    assert!(result.is_null());
                }
                route.connect().await.unwrap().disconnect();
            };
            tokio::join!(window, serve(&listener, &host, &capabilities, &requests));
        }
    })
    .await
    .unwrap();
    route.close();
}

#[tokio::test]
async fn local_routine_execution_uses_the_issued_root_id_for_run_and_history() {
    for supports_confirmation in [false, true] {
        local_routine_execution(supports_confirmation).await;
    }
}

async fn local_routine_execution(supports_confirmation: bool) {
    let dir = tempfile::Builder::new()
        .prefix("sv-routine-owner-")
        .tempdir_in("/tmp")
        .unwrap();
    let host = Arc::new(RuntimeHost::open(dir.path()).unwrap());
    let LocalStart::Serve(listener) = start_or_connect(host.clone()).await.unwrap() else {
        panic!()
    };
    let root = dir.path().join("project");
    fs::create_dir(&root).unwrap();
    let project = host.local_project_address("local-project-id".into());
    let route = Arc::new(RemoteProject::local(
        root.clone(),
        root.clone(),
        project.clone(),
        Arc::new(LocalControl::new(dir.path(), "test")),
    ));
    let design = root.join("Design");
    let other = root.join("Other");
    for path in [&design, &other] {
        fs::create_dir(path).unwrap();
    }
    let root_id = project.project_id.as_str();
    let catalogue_target = |id| {
        json!({
            "routineRunId": "run",
            "launchId": "launch",
            "sessionId": "custom-fixture:acp:session",
            "spaceId": id,
            "ownerPath": ".",
            "ownerKind": "registered_space",
        })
    };
    // Call the real project route. A child can itself be issued the literal
    // "root" as its ID. Its Space address must remain distinct from the root.
    let requests = [
        ("routines_dispatch_manual", &root, root_id, None),
        ("routines_read_history", &root, root_id, None),
        ("routines_read_history", &root, "root", None),
        ("routines_read_history", &design, "design", Some("design")),
        ("routines_get_automatic_consent", &root, root_id, None),
        ("routines_set_automatic_consent", &root, root_id, None),
        (
            "routines_get_automatic_consent",
            &other,
            "root",
            Some("root"),
        ),
        (
            "routines_set_automatic_consent",
            &other,
            "root",
            Some("root"),
        ),
    ];
    let peer =
        async {
            let mut capabilities = vec![
                Capability::ProjectDetails,
                Capability::Pages,
                Capability::Routines,
                Capability::AgentSessions,
            ];
            if supports_confirmation {
                capabilities.push(Capability::RoutineRestartConfirmation);
            }
            let mut channel = accept_requests(
                &listener,
                &host,
                &capabilities,
                &["interest", "list_spaces"],
            )
            .await;
            for (operation, _, _, child) in requests {
                let Some(Frame::Json(request)) = read_frame(&mut channel).await.unwrap() else {
                    panic!()
                };
                assert_eq!(request["operation"], operation);
                let address = RequestAddress::Space {
                    project: project.clone(),
                    space_id: child.map(str::to_owned),
                };
                assert_eq!(request["address"], json!(address));
                let params = &request["params"];
                assert_eq!(params["spaceId"], child.unwrap_or("root"));
                assert!(params.get("projectPath").is_none() && params.get("spacePath").is_none());
                if operation == "routines_dispatch_manual" {
                    assert!(request["key"]["key"].is_string());
                    assert_eq!(params["routineId"], "routine:abc");
                    assert_eq!(
                        params.get("supportsConfirmation"),
                        supports_confirmation.then_some(&json!(true))
                    );
                    assert!(params.get("confirmedPreviousRunId").is_none());
                    assert_eq!(params["expectedFingerprint"], "same-definition");
                    assert_eq!(params["ownerPath"], ".");
                    assert_eq!(params["ownerKind"], "registered_space");
                } else {
                    assert_eq!(params["ownerPath"], "Tasks");
                    assert_eq!(params["ownerKind"], "collection_directory");
                    if operation == "routines_set_automatic_consent" {
                        assert_eq!(params["enabled"], true);
                    }
                }
                send(
                &mut channel,
                json!({
                    "type":"reply", "id":request["id"], "instance_id":host.identity().instance_id,
                    "outcome":{"status":"ok", "value":null}
                }),
            )
            .await;
            }
            if supports_confirmation {
                let Some(Frame::Json(request)) = read_frame(&mut channel).await.unwrap() else {
                    panic!()
                };
                assert_eq!(request["operation"], "routines_dispatch_manual");
                assert_eq!(request["params"]["confirmedPreviousRunId"], "previous");
                assert_eq!(request["params"]["supportsConfirmation"], true);
                send(&mut channel, json!({
                "type":"reply", "id":request["id"], "instance_id":host.identity().instance_id,
                "outcome":{"status":"ok", "value":null}
            })).await;
            }
            // The catalogue is a typed Project call. Its nested owner keeps the
            // issued id, including a child id, for server-side source admission.
            for id in [root_id, "design", "root"] {
                let Some(Frame::Json(request)) = read_frame(&mut channel).await.unwrap() else {
                    panic!()
                };
                assert_eq!(request["operation"], "agent_sessions_refresh");
                assert_eq!(
                    request["address"],
                    json!(RequestAddress::Project {
                        project: project.clone()
                    })
                );
                assert_eq!(
                    request["params"],
                    json!({ "routineTarget": catalogue_target(id) })
                );
                send(
                &mut channel,
                json!({
                    "type":"reply", "id":request["id"], "instance_id":host.identity().instance_id,
                    "outcome":{"status":"ok", "value":{"projectPath":root,"sessions":[]}}
                }),
            )
            .await;
            }
            assert_eq!(read_frame(&mut channel).await.unwrap(), None);
        };
    let window = async {
        let mut run = json!({
            "projectPath":root, "spacePath":root, "spaceId":root_id,
            "ownerPath":".", "ownerKind":"registered_space", "routineId":"routine:abc",
            "expectedFingerprint":"same-definition"
        });
        for (operation, path, id, _) in requests {
            let mut input = json!({
                "projectPath":root, "spacePath":path, "spaceId":id,
                "ownerPath":"Tasks", "ownerKind":"collection_directory"
            });
            match operation {
                "routines_dispatch_manual" => input = run.clone(),
                "routines_read_history" => {
                    input["routineId"] = json!("routine:abc");
                    input["limit"] = json!(10);
                }
                "routines_set_automatic_consent" => input["enabled"] = json!(true),
                _ => {}
            }
            route.call(operation, input, None).await.unwrap();
            if operation == "routines_dispatch_manual" {
                // Initial connection hydrates the list of issued child paths.
                let mut spaces = route.spaces.lock().unwrap();
                spaces.insert("design".into(), design.to_str().unwrap().into());
                spaces.insert("root".into(), other.to_str().unwrap().into());
            }
        }
        let mut confirmed = run.clone();
        confirmed["confirmedPreviousRunId"] = json!("previous");
        let response = route
            .call("routines_dispatch_manual", confirmed, None)
            .await;
        if supports_confirmation {
            response.unwrap();
        } else {
            assert!(matches!(response, Err(RuntimeError::CapabilityUnavailable)));
        }
        for (path, id) in [
            (&root, "different-project"),
            (&root, "design"),
            (&design, "root"),
            (&design, root_id),
        ] {
            run["spacePath"] = json!(path);
            run["spaceId"] = json!(id);
            assert!(matches!(
                route
                    .call("routines_dispatch_manual", run.clone(), None)
                    .await,
                Err(RuntimeError::AddressDenied)
            ));
        }
        for id in [root_id, "design", "root"] {
            route
                .call(
                    "agent_sessions_refresh",
                    json!({"projectPath":root,"routineTarget":catalogue_target(id)}),
                    None,
                )
                .await
                .unwrap();
        }
        assert!(matches!(
            route
                .call(
                    "agent_sessions_refresh",
                    json!({"projectPath":dir.path(),"routineTarget":catalogue_target(root_id)}),
                    None,
                )
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        route.close();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(peer, window);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn welcome_admits_the_window_before_any_project_request_on_open_and_reconnect() {
    tokio::time::timeout(Duration::from_secs(10), exercise_admission())
        .await
        .unwrap();
}

async fn exercise_admission() {
    use Capability::{AgentSessions, Pages, ProjectDetails};

    let dir = tempfile::Builder::new()
        .prefix("svode-adm-")
        .tempdir_in("/tmp")
        .unwrap();
    let server = Arc::new(RuntimeHost::open(dir.path()).unwrap());
    let LocalStart::Serve(listener) = start_or_connect(server.clone()).await.unwrap() else {
        panic!()
    };
    let root = dir.path().join("project");
    fs::create_dir(&root).unwrap();
    let _claim = listener.owner().claim_project(&root).unwrap();
    let address = server.local_project_address("test".into());
    let make_remote = || {
        Arc::new(RemoteProject::local(
            root.clone(),
            root.canonicalize().unwrap(),
            address.clone(),
            Arc::new(LocalControl::new(dir.path(), "test")),
        ))
    };

    for missing_base in [[ProjectDetails], [Pages]] {
        let candidate = make_remote();
        let (opening, ()) = tokio::join!(
            candidate.connect(),
            serve(&listener, &server, &missing_base, &[])
        );
        assert!(matches!(opening, Err(RuntimeError::CapabilityUnavailable)));
    }

    let opened = async {
        let remote = make_remote();
        remote.connect().await.unwrap();
        call(&remote, "watch_space", json!({"space": root})).await;
        let hold = call(&remote, "agent_sessions_hold_catalog", json!({})).await;
        remote.connect().await.unwrap().disconnect();
        (remote, hold)
    };
    let ((remote, hold), ()) = tokio::join!(
        opened,
        serve(
            &listener,
            &server,
            &[ProjectDetails, Pages, AgentSessions],
            &[
                "interest",
                "list_spaces",
                "interest",
                "watch_space",
                "agent_sessions_hold_catalog"
            ]
        )
    );
    for missing_base in [[Pages], [ProjectDetails]] {
        remote.state.lock().await.session.recovery.retry_now(false);
        let (connection, ()) = tokio::join!(
            remote.connect(),
            serve(&listener, &server, &missing_base, &[])
        );
        assert!(matches!(
            connection,
            Err(RuntimeError::CapabilityUnavailable)
        ));
    }

    remote.state.lock().await.session.recovery.retry_now(false);
    let resumed = async {
        let body = call(
            &remote,
            "read_page",
            json!({"space": root, "path": "page.md"}),
        )
        .await;
        assert_eq!(body["body"], "Served page");
        assert!(matches!(
            remote
                .call("repository_access_get", json!({"spacePath": root}), None)
                .await,
            Err(RuntimeError::CapabilityUnavailable)
        ));
        assert!(matches!(
            remote
                .call("agent_sessions_hold_catalog", json!({}), None)
                .await,
            Err(RuntimeError::CapabilityUnavailable)
        ));
        call(
            &remote,
            "agent_sessions_release_catalog",
            json!({"hold": hold}),
        )
        .await;
        remote.close();
    };
    tokio::join!(
        resumed,
        serve(
            &listener,
            &server,
            &[ProjectDetails, Pages],
            &[
                "interest",
                "interest",
                "watch_space",
                "list_spaces",
                "read_page"
            ]
        )
    );
}

#[tokio::test]
async fn prepared_installed_route_refuses_fixture_config_without_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("noninstalled");
    assert!(
        RemoteRoutes::client_only(config.clone())
            .local_start_intent()
            .is_err()
    );
    let routes = RemoteRoutes::client_only_installed(config.clone());
    let intent = routes.local_start_intent().unwrap();
    assert!(matches!(
        &intent,
        local::LocalHostIntent::ExplicitInstalledStart
    ));
    assert!(matches!(
        routes.local_host(intent).await,
        Err(RuntimeError::Operation { code, .. }) if code == "RECOVERY_FAILED"
    ));
    assert!(!config.exists());
    let pinned = directory.path().join("pinned-fixture");
    let routes = RemoteRoutes::client_only_with_executable(config, pinned.clone());
    assert!(matches!(
        routes.local_start_intent().unwrap(),
        local::LocalHostIntent::ExplicitStart(path) if path == pinned
    ));
}

#[tokio::test]
async fn prepared_local_open_denies_missing_base_capability_without_requesting_open() {
    use Capability::{LocalProjectOpen, Pages, ProjectDetails};

    let dir = tempfile::Builder::new()
        .prefix("sv-route-cap-")
        .tempdir_in("/tmp")
        .unwrap();
    let server = Arc::new(RuntimeHost::open(dir.path()).unwrap());
    let LocalStart::Serve(listener) = start_or_connect(server.clone()).await.unwrap() else {
        panic!()
    };
    let routes = RemoteRoutes::client_only(dir.path().to_owned());
    let path = dir.path().join("missing");

    for caps in [
        [LocalProjectOpen, ProjectDetails],
        [Pages, ProjectDetails],
        [LocalProjectOpen, Pages],
    ] {
        let opening = async {
            let host = routes
                .local_host(local::LocalHostIntent::JoinOnly)
                .await
                .unwrap();
            routes
                .open_local_project("window", host, path.clone())
                .await
        };
        let (result, ()) = tokio::join!(opening, serve(&listener, &server, &caps, &[]));
        assert!(matches!(result, Err(RuntimeError::CapabilityUnavailable)));
        assert!(routes.window("window").is_none());
        assert!(!path.exists());
    }
}

#[tokio::test]
async fn prepared_local_host_rejects_a_foreign_identity_before_any_action() {
    let dir = tempfile::Builder::new()
        .prefix("sv-route-owner-")
        .tempdir_in("/tmp")
        .unwrap();
    let server = Arc::new(RuntimeHost::open(dir.path()).unwrap());
    let LocalStart::Serve(listener) = start_or_connect(server.clone()).await.unwrap() else {
        panic!()
    };
    let routes = RemoteRoutes::client_only(dir.path().to_owned());
    let serve = async {
        let (mut channel, _) = listener.accept().await.unwrap();
        let Some(Frame::Json(hello)) = read_frame(&mut channel).await.unwrap() else {
            panic!()
        };
        assert_eq!(hello["type"], "hello");
        let identity = server.identity();
        let mut machine = identity.machine.clone();
        machine.id = uuid::Uuid::new_v4();
        send(&mut channel, json!({
            "type": "welcome", "generation": 1, "build": "test",
            "machine": machine, "instanceId": identity.instance_id,
            "capabilities": [Capability::Git], "projection": "interface", "caller": identity.owner()
        })).await;
        assert_eq!(read_frame(&mut channel).await.unwrap(), None);
    };
    let (result, ()) = tokio::join!(routes.local_host(local::LocalHostIntent::JoinOnly), serve);
    assert!(matches!(result, Err(RuntimeError::AddressDenied)));
}

#[tokio::test]
async fn prepared_local_lost_create_requires_exact_key_readback_without_automatic_replay() {
    use svode_protocol::RequestAddress;

    let dir = tempfile::Builder::new()
        .prefix("sv-lost-local-")
        .tempdir_in("/tmp")
        .unwrap();
    let server = Arc::new(RuntimeHost::open(dir.path()).unwrap());
    let LocalStart::Serve(listener) = start_or_connect(server.clone()).await.unwrap() else {
        panic!()
    };
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let address = ProjectAddress {
        machine_id: server.identity().machine.id,
        project_id: "project".into(),
    };
    let route = Arc::new(RemoteProject::local(
        project.clone(),
        project.clone(),
        address.clone(),
        Arc::new(LocalControl::new(dir.path(), "test")),
    ));
    let expected = RequestAddress::Space {
        project: address.clone(),
        space_id: None,
    };
    let create = json!({"space":project,"parentPath":null,"title":"Once"});
    let serve =
        async {
            let identity = server.identity();
            let welcome =
                async |channel: &mut LocalChannel| {
                    let Some(Frame::Json(hello)) = read_frame(channel).await.unwrap() else {
                        panic!()
                    };
                    assert_eq!(hello["type"], "hello");
                    send(
                        channel,
                        json!({
                            "type":"welcome", "generation":1, "build":"test",
                            "machine":identity.machine, "instanceId":identity.instance_id,
                            "capabilities":[Capability::Pages, Capability::ProjectDetails],
                            "projection":"interface", "caller":identity.owner()
                        }),
                    )
                    .await;
                    for (name, value) in [("interest", Value::Null), ("list_spaces", json!([]))] {
                        let Some(Frame::Json(request)) = read_frame(channel).await.unwrap() else {
                            panic!()
                        };
                        assert_eq!(request.get("operation").unwrap_or(&request["type"]), name);
                        send(channel, json!({
                    "type":"reply", "id":request["id"], "instance_id":identity.instance_id,
                    "outcome":{"status":"ok", "value":value}
                })).await;
                    }
                };
            let (mut channel, _) = listener.accept().await.unwrap();
            welcome(&mut channel).await;
            let Some(Frame::Json(request)) = read_frame(&mut channel).await.unwrap() else {
                panic!()
            };
            assert_eq!(request["operation"], "create_page");
            assert_eq!(request["address"], json!(expected));
            let key = request["key"].clone();
            // The operation was accepted, but the reply is lost. A second
            // connection may ask for the outcome, never dispatch create again.
            drop(channel);
            let (mut channel, _) = listener.accept().await.unwrap();
            welcome(&mut channel).await;
            for value in [
                json!({"status":"running"}),
                json!({"status":"completed","value":{"path":"Once.md"}}),
            ] {
                let Some(Frame::Json(request)) = read_frame(&mut channel).await.unwrap() else {
                    panic!()
                };
                assert_eq!(request["type"], "operation_outcome");
                assert_eq!(request["operation"], "create_page");
                assert_eq!(request["address"], json!(expected));
                assert_eq!(request["key"], key);
                send(
                    &mut channel,
                    json!({
                        "type":"reply", "id":request["id"],"instance_id":identity.instance_id,
                        "outcome":{"status":"ok","value":value}
                    }),
                )
                .await;
            }
            assert_eq!(read_frame(&mut channel).await.unwrap(), None);
        };
    let call = async {
        let result = route.call("create_page", create.clone(), None).await;
        let Err(RuntimeError::CreationOutcomeUnknown { key }) = result else {
            panic!("an accepted, unconfirmed local create needs an explicit key check: {result:?}")
        };
        assert_eq!(
            route
                .check_creation("create_page", create.clone(), key)
                .await
                .unwrap(),
            json!({"status":"running"})
        );
        assert_eq!(
            route
                .check_creation("create_page", create, key)
                .await
                .unwrap()["value"]["path"],
            "Once.md"
        );
        route.close();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(serve, call);
    })
    .await
    .unwrap();
}
