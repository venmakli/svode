use super::*;
use crate::mcp::active::ActiveProjectState;
use svode_protocol::{OperationKey, routing::names::LOCAL_AUTOMATION_CONTEXT};
use svode_runtime::lifecycle::StopOutcome;
use svode_runtime::lifecycle::local_automation::LocalAutomationContext;

async fn notice(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    name: &str,
    phase: Option<&str>,
) -> Value {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let value = receiver.recv().await.expect("relay remains subscribed");
            if value["name"] == name
                && phase.is_none_or(|phase| value["payload"]["status"]["phase"] == phase)
            {
                return value;
            }
        }
    })
    .await
    .expect("expected exact-source relay notification")
}

async fn restored_home(routes: &RemoteRoutes, control: &LocalControl) -> uuid::Uuid {
    let observer = control.join_only().await.unwrap().unwrap();
    let instance = observer.hello().instance_id;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !routes
            .retained_local_home()
            .await
            .is_some_and(|home| home.native_instance() == instance)
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("Home reacquired the replacement without explicit startup");
    let context = observer
        .call(RequestAddress::Host, LOCAL_AUTOMATION_CONTEXT, Map::new())
        .await
        .unwrap();
    let context: LocalAutomationContext = serde_json::from_value(context).unwrap();
    assert_eq!(context.active_connections, 1);
    instance
}

async fn stop_externally(control: &LocalControl, process: &mut Child) {
    assert_eq!(
        control.stop(None).await.unwrap(),
        Some(StopOutcome::Stopping)
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(8), process.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_recovery_is_join_only_and_reads_the_original_source() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(45), exercise(binary))
        .await
        .expect("prepared local recovery scenario");
}

async fn exercise(binary: PathBuf) {
    use local::LocalHostIntent::JoinOnly;
    let fixture = tempfile::Builder::new()
        .prefix("sv-lrecover-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = fixture.path().join("home");
    let config = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/svode-test")
    } else {
        home.join("config/svode-test")
    };
    fs::create_dir_all(&config).unwrap();
    let first = fixture.path().join("first");
    let second = fixture.path().join("second");
    for (path, id, body) in [
        (&first, "first-copy", "First body\n"),
        (&second, "second-copy", "Second body\n"),
    ] {
        scaffold::scaffold(path, "Same name", "", "", scaffold::Storage::Own).unwrap();
        fs::write(path.join("note.md"), body).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Recovery Fixture"],
            vec!["config", "user.email", "recovery@example.invalid"],
        ] {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(path)
                    .args(args)
                    .status()
                    .await
                    .unwrap()
                    .success()
            );
        }
        registry::add(&config, id, path.to_str().unwrap()).unwrap();
    }
    let mut installed = InstalledProcess {
        binary,
        home,
        config: config.clone(),
        data: config.clone(),
        project: first.clone(),
    };
    let routes = RemoteRoutes::client_only(config.clone());
    let control = LocalControl::new(&config, "test");
    let mut process = installed.spawn();
    let host = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(channel) = routes.local_host(JoinOnly).await {
                break channel;
            }
            assert!(process.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let route = routes
        .open_local_project("main", host, first.clone())
        .await
        .unwrap();
    let active = ActiveProjectState::new();
    routes
        .set_prepared_mcp_context(&active, "main", true, &route.root_key(), None, None)
        .unwrap();
    routes
        .retain_local_home(JoinOnly, &active, |_| {})
        .await
        .unwrap();
    let writer = routes
        .open_local_project(
            "writer",
            routes.local_host(JoinOnly).await.unwrap(),
            first.clone(),
        )
        .await
        .unwrap();
    let read = json!({"space": first, "path":"note.md"});
    let scope = SignalScope::Space {
        project: first.to_string_lossy().into_owned(),
        space: first.to_string_lossy().into_owned(),
    };
    let (send, mut notices) = tokio::sync::mpsc::unbounded_channel();
    let relay = {
        let route = route.clone();
        tokio::spawn(async move {
            route
                .relay_signals(|value| {
                    let _ = send.send(value);
                })
                .await;
        })
    };
    let connected = notice(&mut notices, "runtime:connection", Some("connected")).await;
    assert_eq!(connected["payload"]["projectPath"], json!(first));
    route.set_interest(scope.clone(), true).await.unwrap();
    call(
        &route,
        "watch_space",
        json!({"space":first,"watchFiles":true}),
    )
    .await;
    let old = route.connect().await.unwrap();
    let instance = old.hello().instance_id;
    let old_generation = route.state.lock().await.session.generation();
    assert_eq!(
        writer.connect().await.unwrap().hello().instance_id,
        instance
    );
    let target = route.root_target();
    let key: OperationKey = old.operation_key();
    let accepted = old
        .call_keyed(
            target.clone(),
            "create_page",
            Map::from_iter([("title".into(), json!("Created once"))]),
            key,
        )
        .await
        .unwrap();
    let version = call(&writer, "read_page", read.clone()).await["source_version"].clone();
    let request = Map::from_iter([
        ("path".into(), json!("note.md")),
        ("content".into(), json!("After loss\n")),
        ("sourceVersion".into(), version),
    ]);
    // Treat an accepted write/create as an interrupted delivery at the
    // client boundary. Only the current source and key may prove its result.
    writer
        .connect()
        .await
        .unwrap()
        .call(target.clone(), "write_page_body", request.clone())
        .await
        .unwrap();
    old.disconnect();
    assert_eq!(
        route
            .check_creation(
                "create_page",
                json!({"space":first,"parentPath":null,"title":"Created once"}),
                key,
            )
            .await
            .unwrap()["value"],
        accepted
    );
    let mut body_check = Value::Object(request);
    body_check["space"] = json!(first);
    let checked = route.check_body(body_check).await.unwrap();
    assert_eq!(checked["status"], "completed");
    assert_eq!(checked["value"]["write_nonce"], "");
    assert!(checked["value"]["new_path"].is_null());
    let refreshed = notice(&mut notices, "runtime:refresh", None).await;
    assert_eq!(refreshed["payload"]["projectPath"], json!(first));
    assert!(
        refreshed["payload"]["spaces"]
            .as_array()
            .unwrap()
            .contains(&json!(first))
    );
    let next = route.connect().await.unwrap();
    assert_ne!(
        route.state.lock().await.session.generation(),
        old_generation
    );
    assert_eq!(next.hello().instance_id, instance);
    assert_eq!(
        call(&route, "read_page", read.clone()).await["body"],
        "After loss\n"
    );
    assert!(
        route
            .state
            .lock()
            .await
            .session
            .interests
            .confirmed()
            .contains(&route.root_target(), Capability::Pages)
    );
    // The existing interest must be live on the reconnected channel, not
    // merely present in the client's bookkeeping.
    let visible = call(
        &writer,
        "create_page",
        json!({"space":first,"parentPath":null,"title":"After resubscribe"}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let signal = notices.recv().await.unwrap();
            if signal["name"] == "file:created" && signal["payload"]["path"] == visible["path"] {
                assert_eq!(signal["payload"]["space"], json!(first));
                break;
            }
        }
    })
    .await
    .expect("second client creation invalidates the restored exact scope");

    // Stopped means join-only probes cannot restart the server. Keep the
    // original route, retry and readback without a launch or selection.
    stop_externally(&control, &mut process).await;
    notice(&mut notices, "runtime:connection", Some("runtimeStopped")).await;
    assert!(route.retry_connection().await.is_err());
    assert!(route.call("read_page", read.clone(), None).await.is_err());
    assert!(control.status().await.unwrap().is_none());
    assert_eq!(
        route.connection_status(&first.to_string_lossy()).unwrap()["phase"],
        "runtimeStopped"
    );
    assert!(routes.retained_local_home().await.is_none());

    // Both independent subscriptions recover when the new server already
    // serves A. No explicit project Retry, open or launch by Desktop.
    let mut process = installed.spawn();
    notice(&mut notices, "runtime:connection", Some("restarted")).await;
    notice(&mut notices, "runtime:refresh", None).await;
    let restarted = restored_home(&routes, &control).await;
    assert_ne!(restarted, instance);
    assert_eq!(
        route.connect().await.unwrap().hello().instance_id,
        restarted
    );
    assert_eq!(
        call(&route, "read_page", read.clone()).await["body"],
        "After loss\n"
    );
    stop_externally(&control, &mut process).await;
    notice(&mut notices, "runtime:connection", Some("runtimeStopped")).await;

    // A different explicitly opened copy cannot authorize the original
    // project's refresh/readback. Start the new instance with only copy B.
    installed.project = second.clone();
    let mut process = installed.spawn();
    notice(
        &mut notices,
        "runtime:connection",
        Some("projectUnavailable"),
    )
    .await;
    assert_ne!(restored_home(&routes, &control).await, restarted);
    assert!(matches!(
        route.retry_connection().await,
        Err(RuntimeError::AddressDenied)
    ));
    assert_eq!(
        fs::read_to_string(second.join("note.md")).unwrap(),
        "Second body\n"
    );
    let admitted = routes
        .open_local_project(
            "writer",
            routes.local_host(JoinOnly).await.unwrap(),
            first.clone(),
        )
        .await
        .unwrap();
    route.retry_connection().await.unwrap();
    let restarted = notice(&mut notices, "runtime:connection", Some("restarted")).await;
    assert_eq!(restarted["payload"]["projectPath"], json!(first));
    notice(&mut notices, "runtime:refresh", None).await;
    assert_ne!(route.connect().await.unwrap().hello().instance_id, instance);
    assert!(matches!(
        route.recover_key(target.clone(), "create_page", key).await,
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    assert_eq!(
        call(&route, "read_page", read.clone()).await["body"],
        "After loss\n"
    );
    let stale = route.clone();
    // Retarget the original window: the old route may not read/modify the
    // new copy or report a late outcome back into the new context.
    let retargeted = routes
        .open_local_project(
            "main",
            routes.local_host(JoinOnly).await.unwrap(),
            second.clone(),
        )
        .await
        .unwrap();
    assert!(!routes.current("main", &stale));
    assert_eq!(
        routes.with_current("main", &stale, || panic!("retired stream must not emit")),
        None::<bool>
    );
    assert_eq!(
        routes.with_current("main", &retargeted, || true),
        Some(true)
    );
    assert!(matches!(
        stale.recover_key(target, "create_page", key).await,
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    assert!(matches!(
        routes.route_call("main", "read_page", &read),
        Err(RuntimeError::AddressDenied)
    ));
    assert_eq!(
        call(
            &retargeted,
            "read_page",
            json!({"space":second,"path":"note.md"})
        )
        .await["body"],
        "Second body\n"
    );
    assert_eq!(
        fs::read_dir(&first)
            .unwrap()
            .flatten()
            .filter(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("Created once"))
            .count(),
        1
    );
    relay.abort();
    routes.detach_local_home().await;
    admitted.close();
    retargeted.close();
    process.kill().await.unwrap();
}
