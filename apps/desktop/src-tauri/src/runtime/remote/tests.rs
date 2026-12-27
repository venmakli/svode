mod active_context;
mod admission;
mod catalogue;
mod content;
mod copies;
mod data;
mod device_agents;
mod git;
mod imports;
mod linked;
mod native_intents;
mod process_apps;
mod recovery;
mod routines;
mod search;
mod sessions;
mod storage;
mod terminals;
use super::*;

use std::fs;
use std::os::unix::fs::symlink;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Map;
use svode_agents::identity::SessionKey;

use svode_core::project::{registry, scaffold};
use svode_runtime::identity::RuntimeHost;
use svode_runtime::local::LocalOwner;
use tokio::process::{Child, Command};

fn test_routes() -> RemoteRoutes {
    RemoteRoutes::client_only(PathBuf::from("/unused-test-routes"))
}

fn ensure_server_profile(config: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if !registry::file(config).exists() {
        registry::initialize_new_registry(config).unwrap();
    }
    seed_registered_routine_stores(config);
    if config.join(".rt/d").exists() {
        return;
    }
    fs::set_permissions(config, fs::Permissions::from_mode(0o700)).unwrap();
    let host = RuntimeHost::open(config).unwrap();
    LocalOwner::elect_for_test(&host).unwrap();
}

fn seed_registered_routine_stores(config: &Path) {
    let Ok(registered) = registry::read_existing(config) else {
        return;
    };
    let mut missing = Vec::new();
    for entry in registered.spaces {
        let Ok(root) = Path::new(&entry.path).canonicalize() else {
            continue;
        };
        if !root.join(".svode").is_dir() {
            continue;
        }
        if !svode_core::routines::storage::database_path(&root).exists() {
            missing.push((
                svode_core::index::IndexKey::Root(root.clone()),
                root.clone(),
            ));
        }
        if let Ok(spaces) = svode_core::page::registered_spaces(&root) {
            for space in spaces {
                if svode_core::page::space_reference_status(
                    &root,
                    &space.path,
                    space.repo.as_deref(),
                ) == svode_core::page::SpaceReadiness::Ready
                {
                    let dir = root.join(&space.path);
                    if !svode_core::routines::storage::database_path(&dir).exists() {
                        missing.push((
                            svode_core::index::IndexKey::Space {
                                project: root.clone(),
                                space_id: space.id,
                            },
                            dir,
                        ));
                    }
                }
            }
        } else if let Ok(entries) = fs::read_dir(&root) {
            for child in entries.flatten() {
                let dir = child.path();
                if dir.is_dir()
                    && dir.join(".svode").is_dir()
                    && !svode_core::routines::storage::database_path(&dir).exists()
                {
                    missing.push((
                        svode_core::index::IndexKey::Space {
                            project: root.clone(),
                            space_id: child.file_name().to_string_lossy().into_owned(),
                        },
                        dir,
                    ));
                }
            }
        }
    }
    if missing.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let store = svode_core::routines::store_state::RoutineStoreState::new();
            for (key, dir) in missing {
                store.get_or_create(&key, &dir).await.unwrap();
            }
            store.close_all().await;
        });
    })
    .join()
    .unwrap();
}

struct InstalledProcess {
    binary: PathBuf,
    home: PathBuf,
    config: PathBuf,
    data: PathBuf,
    project: PathBuf,
}

impl InstalledProcess {
    fn spawn(&self) -> Child {
        ensure_server_profile(&self.config);
        Command::new(&self.binary)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.config.parent().unwrap())
            .env("XDG_DATA_HOME", self.data.parent().unwrap())
            .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
            .arg("--project")
            .arg(&self.project)
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }
}

fn binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SVODE_TEST_SERVER") {
        let binary = PathBuf::from(path);
        assert!(binary.is_file(), "missing process fixture at {binary:?}");
        return Some(binary);
    }
    let binary = std::env::current_exe()
        .unwrap()
        .parent()?
        .parent()?
        .join("svode-server");
    // Cargo check may put Tauri's sidecar placeholder beside these tests.
    // A real fixture is passed explicitly when this check is required in CI.
    if std::process::Command::new(&binary)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        Some(binary)
    } else {
        eprintln!("build svode-server or set SVODE_TEST_SERVER for the process check");
        None
    }
}

async fn open_remote(
    routes: &RemoteRoutes,
    window: &str,
    machine_id: uuid::Uuid,
    project_id: &str,
) -> Arc<RemoteProject> {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if let Ok(host) = routes.local_host(local::LocalHostIntent::JoinOnly).await {
                let address = ProjectAddress {
                    machine_id,
                    project_id: project_id.to_owned(),
                };
                if let Ok(local::RegisteredLocalOpening::Opened { route, .. }) = routes
                    .open_local_registered_project(window, host, address, false)
                    .await
                {
                    return route;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap()
}

async fn call(project: &Arc<RemoteProject>, operation: &str, params: Value) -> Value {
    project.call(operation, params, None).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn desktop_route_selects_rejoins_and_releases_the_production_local_process() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(40), exercise_routes(binary))
        .await
        .expect("Desktop router process scenarios must finish");
}

async fn exercise_routes(binary: PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("svode-h-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = dir.path().join("home");
    let services = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/svode-test")
    } else {
        home.join("xdg/svode-test")
    };
    fs::create_dir_all(&services).unwrap();
    let actual = dir.path().join("project");
    let alias = dir.path().join("registered-alias");
    let local = dir.path().join("embedded");
    scaffold::scaffold(&actual, "External", "", "", scaffold::Storage::Own).unwrap();
    scaffold::scaffold(&local, "Embedded", "", "", scaffold::Storage::Own).unwrap();
    let notes = actual.join("notes");
    scaffold::scaffold(&notes, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
    let notes_ref = scaffold::connect_child(&actual, "notes", "Notes", "", None).unwrap();
    fs::write(notes.join("note.md"), "A source\n").unwrap();
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&actual)
            .args(["init", "-q"])
            .status()
            .await
            .unwrap()
            .success()
    );
    symlink(&actual, &alias).unwrap();

    let release_turn = dir.path().join("finish-turn");
    let agent = configure_agent(&services, dir.path(), &release_turn);
    let installed = InstalledProcess {
        binary,
        home,
        config: services.clone(),
        data: services.clone(),
        project: actual.clone(),
    };
    registry::add(&services, "external", alias.to_str().unwrap()).unwrap();
    registry::add(&services, "embedded", local.to_str().unwrap()).unwrap();
    let root = Arc::new(RuntimeHost::open(&services).unwrap());
    let entry = registry::find(&services, "external").unwrap().unwrap();
    let routes = RemoteRoutes::client_only(services.clone());
    let mut process = installed.spawn();
    let remote = open_remote(&routes, "main", root.identity().machine.id, &entry.id).await;
    assert_eq!(remote.config().await.unwrap().name, "External");

    let child = alias.join("notes");
    let spaces = call(&remote, "list_spaces", json!({ "spacePath": alias })).await;
    assert_eq!(spaces[0]["path"], json!(child));
    assert_eq!(spaces[0]["id"], notes_ref.id);
    for (space, id) in [(&alias, entry.id.as_str()), (&child, notes_ref.id.as_str())] {
        let catalog = call(
            &remote,
            "routines_list",
            json!({
                "projectPath":alias,"spacePath":space,"spaceId":id,
                "ownerKind":"registered_space","ownerPath":"."
            }),
        )
        .await;
        assert_eq!(catalog["owner"]["spaceId"], id);
        assert!(catalog["routines"].as_array().unwrap().is_empty());
    }
    let read_params = json!({ "space": child, "path": "note.md" });
    let route = |window, name, params: &Value| {
        svode_runtime::route_operation(name, params, |target, metadata| {
            routes.for_call(window, &target, metadata)
        })
        .unwrap()
    };
    assert!(route("main", "read_page", &read_params).unwrap().is_some());
    assert!(matches!(
        route("other", "read_page", &read_params),
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        route(
            "other",
            "read_page",
            &json!({"space": local, "path": "note.md"})
        ),
        Err(RuntimeError::AddressDenied)
    ));
    assert_eq!(
        call(&remote, "reindex_project", json!({"projectPath": alias})).await,
        Value::Null
    );
    assert!(matches!(
        remote
            .call(
                "read_page",
                json!({
                    "space": child, "path": "../README.md"
                }),
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));

    let snapshot = call(&remote, "read_page", read_params.clone()).await;
    let source = snapshot["source_version"].clone();
    let large = "Edited from Desktop.\n".repeat(3_500);
    let written = call(&remote, "write_page_body", json!({
        "space": child, "projectPath": alias, "path": "note.md", "content": large, "sourceVersion": source
    })).await;
    assert_ne!(written["source_version"], source);
    assert!(matches!(remote.call("write_page_body", json!({
        "space": child, "projectPath": alias, "path": "note.md", "content": "old", "sourceVersion": source
    }), None).await, Err(RuntimeError::Operation { code, .. }) if code == "source_stale"));
    assert_eq!(
        call(&remote, "read_page", read_params.clone()).await["body"],
        large
    );

    call(&remote, "watch_space", json!({ "space": child })).await;
    let relay = remote.connect().await.unwrap();
    let instance = relay.hello().instance_id;
    let second_routes = RemoteRoutes::client_only(services.clone());
    let second = open_remote(
        &second_routes,
        "second",
        root.identity().machine.id,
        &entry.id,
    )
    .await;
    call(&second, "watch_space", json!({ "space": child })).await;
    let second_relay = second.connect().await.unwrap();
    assert_eq!(instance, second_relay.hello().instance_id);
    let access = call(
        &remote,
        "repository_access_get",
        json!({ "spacePath": child }),
    )
    .await;
    assert_eq!(access["status"], "local");
    call(
        &second,
        "repository_access_activate",
        json!({"spacePath": alias}),
    )
    .await;
    for (project, channel) in [(&remote, &relay), (&second, &second_relay)] {
        loop {
            if let Some(signal) = project
                .translate(channel, channel.next_signal().await.unwrap())
                .await
                && signal["name"] == "git:repository-access-changed"
            {
                assert_eq!(signal["payload"]["repositoryId"], access["repositoryId"]);
                break;
            }
        }
    }
    fs::write(notes.join("note.md"), "Outside both clients\n").unwrap();
    for (project, channel) in [(&remote, &relay), (&second, &second_relay)] {
        loop {
            if let Some(signal) = project
                .translate(channel, channel.next_signal().await.unwrap())
                .await
                && signal["payload"]["path"] == "note.md"
            {
                assert_eq!(signal["payload"]["space"], json!(child));
                break;
            }
        }
    }

    let started = call(
        &remote,
        "agent_runtime_start_session",
        json!({
            "cwd": child, "agent": agent, "settings": [],
            "prompt": [{"type": "text", "text": "One routed turn"}]
        }),
    )
    .await;
    assert_eq!(started["outcome"], "started", "{started:?}");
    while !release_turn.with_extension("entered").is_file() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (first_activity, mut left) = activity(&remote, &started["session"]).await;
    let (second_activity, mut right) = activity(&second, &started["session"]).await;
    assert_eq!(left.recv().await.unwrap()["type"], "snapshot");
    assert_eq!(right.recv().await.unwrap()["type"], "snapshot");
    call(
        &remote,
        "agent_runtime_unsubscribe",
        json!({"subscription": first_activity}),
    )
    .await;
    relay.disconnect();
    second_relay.disconnect();
    while right.recv().await.unwrap()["type"] != "snapshot" {}
    fs::write(&release_turn, "").unwrap();
    loop {
        let message = right.recv().await.unwrap();
        assert_eq!(message["type"], "delta");
        if message.to_string().contains("After disconnect.") {
            break;
        }
    }
    call(
        &second,
        "agent_runtime_unsubscribe",
        json!({"subscription": second_activity}),
    )
    .await;

    // The very same process is also reached through the external-copy
    // connector: Desktop receives issued keys, while the stream is opened
    // at the canonical provider key on the server.
    let address = root.local_project_address(entry.id.clone());
    let copy_services = services.clone();
    let key = routes.prepare_copy(
        address,
        Arc::new(move || {
            let config = copy_services.clone();
            Box::pin(async move {
                let socket = svode_runtime::local::connect(&config)
                    .await
                    .map_err(|_| RuntimeError::RuntimeUnavailable)?;
                svode_runtime::channel::ChannelClient::connect(
                    socket,
                    svode_protocol::ClientHello {
                        client_class: svode_protocol::ClientClass::Desktop,
                        build: "external-activity-test".into(),
                        generations: svode_protocol::SUPPORTED_GENERATIONS,
                    },
                )
                .await
                .map_err(status::channel_failure)
            })
        }),
    );
    let external = routes.project_copy(&key).unwrap();
    let catalogue = call(
        &external,
        "agent_sessions_list_saved",
        json!({"projectPath":key}),
    )
    .await;
    let row = catalogue["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["sourceSessionId"] == "fixture-session")
        .unwrap();
    let opened = call(
        &external,
        "agent_runtime_open_session",
        json!({"projectPath":key, "sessionId":row["id"],"intent":"read","settings":[]}),
    )
    .await;
    assert_eq!(opened["outcome"], "opened");
    let scoped = &opened["session"];
    assert_ne!(scoped, &started["session"]);
    let (follow, mut activity_rx) = activity(&external, scoped).await;
    let snap = activity_rx.recv().await.unwrap();
    assert_eq!(snap["type"], "snapshot");
    assert_eq!(snap["value"]["session"], scoped.clone());
    external.connect().await.unwrap().disconnect();
    loop {
        let next = activity_rx.recv().await.unwrap();
        if next["type"] == "snapshot" {
            assert_eq!(next["value"]["session"], scoped.clone());
            break;
        }
    }
    call(
        &external,
        "agent_runtime_unsubscribe",
        json!({"subscription":follow}),
    )
    .await;
    external.close();

    let wire_target = remote.space_target(&child).unwrap();
    let relay = remote.connect().await.unwrap();
    let key = relay.operation_key();
    let mut create = Map::new();
    create.insert("title".into(), json!("Recovered once"));
    let accepted = relay
        .call_keyed(wire_target.clone(), "create_page", create, key)
        .await
        .unwrap();
    // Treat the accepted response as lost at the Desktop boundary; the next
    // connection recovers it solely by asking for its outcome.
    relay.disconnect();
    assert_eq!(
        remote
            .check_creation(
                "create_page",
                json!({ "space": child, "parentPath": null, "title": "Recovered once" }),
                key
            )
            .await
            .unwrap()["value"],
        accepted
    );
    let version = call(&remote, "read_page", read_params.clone()).await["source_version"].clone();
    let lost = Map::from_iter([
        ("path".into(), json!("note.md")),
        ("content".into(), json!("Read back after loss\n")),
        ("sourceVersion".into(), version),
    ]);
    let previous = remote.connect().await.unwrap();
    previous
        .call(wire_target.clone(), "write_page_body", lost.clone())
        .await
        .unwrap();
    previous.disconnect();
    assert!(
        remote
            .read_body_evidence(
                &wire_target,
                svode_client::outcomes::Body::capture("write_page_body", &lost).unwrap()
            )
            .await
            .is_ok()
    );

    process.kill().await.unwrap();
    call(&remote, "unwatch_space", json!({ "space": child })).await;
    assert!(
        remote
            .state
            .lock()
            .await
            .session
            .interests
            .watched()
            .next()
            .is_none()
    );
    assert!(matches!(
        remote.call("read_page", read_params.clone(), None).await,
        Err(RuntimeError::RuntimeUnavailable)
    ));
    let mut process = installed.spawn();
    loop {
        if let Ok(client) = remote.connect().await
            && client.hello().instance_id != instance
        {
            assert_eq!(client.hello().machine.id, root.identity().machine.id);
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(matches!(
        remote.recover_key(wire_target, "create_page", key).await,
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    assert_eq!(
        call(&remote, "read_page", read_params.clone()).await["body"],
        "Read back after loss\n"
    );
    assert!(routes.release_project("external"));
    assert!(routes.window("main").is_none());
    assert!(matches!(
        remote.call("read_page", read_params, None).await,
        Err(RuntimeError::RuntimeUnavailable)
    ));
    assert!(
        !remote
            .state
            .lock()
            .await
            .client
            .as_ref()
            .is_some_and(|client| !client.is_closed())
    );
    process.kill().await.unwrap();
}

fn configure_agent(services: &Path, directory: &Path, release: &Path) -> String {
    let fake = directory.join("test-acp");
    svode_testkit::write_executable(
        &fake,
        include_str!("../../../../../../crates/svode-server/tests/fixtures/agent.py"),
    )
    .unwrap();
    let setup = svode_agents::host::AgentSetupHost::new(services, services.to_owned());
    for adapter in svode_core::agent_adapters::AgentAdapterKind::ALL {
        setup.set_choice(adapter.as_str(), false).unwrap();
    }
    setup
        .add_custom_agent(
            svode_agents::custom::CustomAgentDefinition {
                name: "Routed fixture".into(),
                command: fake.to_str().unwrap().into(),
                args: vec![release.to_str().unwrap().into()],
                env: Default::default(),
            },
            false,
        )
        .unwrap()
        .0
        .id
        .agent_id()
        .to_string()
}

async fn activity(
    project: &Arc<RemoteProject>,
    session: &Value,
) -> (Value, tokio::sync::mpsc::UnboundedReceiver<Value>) {
    let (send, receive) = tokio::sync::mpsc::unbounded_channel();
    let stream = svode_runtime::stream::Stream::new(move |message| {
        send.send(serde_json::from_str(&message).unwrap()).is_ok()
    });
    let id = project
        .call(
            "agent_runtime_subscribe",
            json!({"session": session, "delegation": true}),
            Some(stream),
        )
        .await
        .unwrap();
    (id, receive)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_client_only_host_and_windows_use_exact_local_process() {
    let Some(binary) = binary() else { return };
    // The native explicit-start path verifies this process's device
    // installation. Run it in a child test process rather than changing
    // the parallel test harness's HOME.
    if let Some(root) = std::env::var_os("SVODE_TEST_DESKTOP_LOCAL_ROUTE_FIXTURE") {
        let root = PathBuf::from(root);
        exercise_prepared_client_route(&root, &binary).await;
        fs::write(root.join("client-proof"), "completed").unwrap();
        return;
    }

    use svode_runtime::lifecycle::{
        BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
    };

    let fixture = tempfile::Builder::new()
        .prefix("sv-route-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = fixture.path();
    let home = root.join("home");
    #[cfg(target_os = "macos")]
    let config = home.join("Library/Application Support/svode-test");
    #[cfg(target_os = "linux")]
    let config = home.join("config/svode-test");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        home.join(".gitconfig"),
        "[user]\n  name = Local Route Fixture\n  email = route@example.invalid\n",
    )
    .unwrap();

    for (folder, id, content) in [
        ("first", "copy-1", "Local first\n"),
        ("second", "copy-2", "Local second\n"),
    ] {
        let project = root.join(folder);
        scaffold::scaffold(&project, "Same name", "", "", scaffold::Storage::Own).unwrap();
        let notes = project.join("notes");
        scaffold::scaffold(&notes, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
        scaffold::connect_child(&project, "notes", "Notes", "", None).unwrap();
        fs::write(notes.join("note.md"), content).unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&project)
                .args(["init", "-q"])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&project)
                .args(["add", "-A"])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&project)
                .args([
                    "-c",
                    "user.name=Route fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "-qm",
                    "Source fixture"
                ])
                .status()
                .await
                .unwrap()
                .success()
        );
        if id == "copy-1" {
            let alias = root.join("alias");
            symlink(&project, &alias).unwrap();
            registry::add(&config, id, alias.to_str().unwrap()).unwrap();
        } else {
            registry::add(&config, id, project.to_str().unwrap()).unwrap();
        }
    }
    let routes = RemoteRoutes::client_only(config.clone());
    assert!(matches!(
        routes.local_host(local::LocalHostIntent::JoinOnly).await,
        Err(RuntimeError::RuntimeUnavailable)
    ));
    assert!(matches!(
        routes.route_call(
            "empty",
            "read_page",
            &json!({"space": root.join("first"), "path": "README.md"})
        ),
        Err(RuntimeError::AddressDenied)
    ));

    // Same isolated on-demand server composition used in 7.2a.2. In this
    // test the child explicitly start-or-joins an already running instance;
    // 7.2a.1 separately exercises cold native manager startup.
    ensure_server_profile(&config);
    let launch = svode_runtime::local::lock_startup(&config).await.unwrap();
    fs::write(
        launch.directory().join("demand.json"),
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
    drop(launch);
    let mut server = Command::new(&binary)
        .arg("--serve-on-demand")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let hold = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(host) = routes.local_host(local::LocalHostIntent::JoinOnly).await {
                break host;
            }
            assert!(server.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();

    // Retain the initial host admission until the explicit host action in
    // the client process has had a chance to join it.
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::remote::tests::prepared_client_only_host_and_windows_use_exact_local_process",
            "--nocapture",
        ])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
        .env("SVODE_TEST_SERVER", &binary)
        .env("SVODE_TEST_DESKTOP_LOCAL_ROUTE_FIXTURE", root)
        .kill_on_drop(true)
        .status();
    assert!(
        tokio::time::timeout(Duration::from_secs(40), child)
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(
        fs::read_to_string(root.join("client-proof")).unwrap(),
        "completed"
    );
    drop(hold);
    server.kill().await.unwrap();
    let _ = server.wait().await;

    // Restart with unreadable `malformed` and `recheck` registrations to
    // verify degraded fallback, retarget refusal, and exact repair recheck.
    let malformed = root.join("malformed");
    fs::create_dir_all(malformed.join(".svode")).unwrap();
    fs::write(malformed.join(".svode/config.json"), b"{").unwrap();
    registry::add(&config, "malformed", malformed.to_str().unwrap()).unwrap();
    let repair_path = root.join("recheck");
    scaffold::scaffold(&repair_path, "Recoverable", "", "", scaffold::Storage::Own).unwrap();
    let config_file = repair_path.join(".svode/config.json");
    let good = fs::read(&config_file).unwrap();
    fs::write(&config_file, b"{").unwrap();
    registry::add(&config, "recheck", repair_path.to_str().unwrap()).unwrap();
    ensure_server_profile(&config);
    let launch = svode_runtime::local::lock_startup(&config).await.unwrap();
    fs::write(
        launch.directory().join("demand.json"),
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
    drop(launch);
    let mut server = Command::new(&binary)
        .arg("--serve-on-demand")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let host = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(host) = routes.local_host(local::LocalHostIntent::JoinOnly).await {
                break host;
            }
            assert!(server.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let second_address = host.address("copy-2".into());
    let local::RegisteredLocalOpening::Opened {
        route: opened_route,
        ..
    } = routes
        .open_local_registered_project("second-open", host, second_address, false)
        .await
        .unwrap()
    else {
        panic!("valid registered selection must hydrate");
    };
    let malformed_address = ProjectAddress {
        machine_id: opened_route.machine_id(),
        project_id: "malformed".into(),
    };
    let local::RegisteredLocalOpening::ConfigUnreadable { project: fallback } = routes
        .open_local_registered_project(
            "second-open",
            routes
                .local_host(local::LocalHostIntent::JoinOnly)
                .await
                .unwrap(),
            malformed_address,
            true,
        )
        .await
        .unwrap()
    else {
        panic!("degraded registered outcome expected");
    };
    assert_eq!(fallback.id, "malformed");
    assert_eq!(
        fallback.config_unreadable,
        Some(svode_core::space_config::Unreadable::NotJson)
    );
    assert!(routes.window("second-open").is_none());
    assert!(opened_route.live().is_err());
    assert_eq!(
        registry::read(&config).unwrap().last_active.as_deref(),
        Some("malformed")
    );
    assert_eq!(
        fs::read(malformed.join(".svode/config.json")).unwrap(),
        b"{"
    );
    assert!(!malformed.join(".svode/index.db").exists());
    let repair_address = ProjectAddress {
        machine_id: opened_route.machine_id(),
        project_id: "recheck".into(),
    };
    let local::RegisteredLocalOpening::ConfigUnreadable { .. } = routes
        .open_local_registered_project(
            "repair",
            routes
                .local_host(local::LocalHostIntent::JoinOnly)
                .await
                .unwrap(),
            repair_address.clone(),
            true,
        )
        .await
        .unwrap()
    else {
        panic!()
    };
    {
        let degraded = routes.local_degraded.lock().unwrap();
        let snapshot = degraded.get("repair").unwrap();
        assert_eq!(snapshot.address, repair_address);
        assert_eq!(PathBuf::from(&snapshot.project.path), repair_path);
    }
    assert!(routes.window("repair").is_none());
    assert!(!repair_path.join(".svode/index.db").exists());
    let last_opened = registry::find(&config, "recheck")
        .unwrap()
        .unwrap()
        .last_opened;
    fs::write(&config_file, good).unwrap();
    routes
        .local_host(local::LocalHostIntent::JoinOnly)
        .await
        .unwrap()
        .recheck_projects()
        .await
        .unwrap();
    let recheck = routes
        .local_degraded
        .lock()
        .unwrap()
        .get("repair")
        .unwrap()
        .recheck();
    let mut wrong_recheck = recheck.clone();
    wrong_recheck.path = root.join("second");
    let wrong = local::OpeningIntent::Registered {
        address: repair_address.clone(),
        record_open: false,
        recheck: Some(wrong_recheck),
    };
    assert!(matches!(
        routes
            .prepare_local_opening(
                "repair",
                routes
                    .local_host(local::LocalHostIntent::JoinOnly)
                    .await
                    .unwrap(),
                wrong,
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let exact = local::OpeningIntent::Registered {
        address: repair_address,
        record_open: false,
        recheck: Some(recheck.clone()),
    };
    let outcome = routes
        .prepare_local_opening(
            "repair",
            routes
                .local_host(local::LocalHostIntent::JoinOnly)
                .await
                .unwrap(),
            exact,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(&outcome, local::LocalOpening::Opened { .. }));
    assert!(
        !routes
            .publish_local_opening("repair", &outcome, Some(&recheck), || {})
            .unwrap()
    );
    assert!(routes.window("repair").is_some());
    assert!(!routes.local_degraded.lock().unwrap().contains_key("repair"));
    assert_eq!(
        registry::find(&config, "recheck")
            .unwrap()
            .unwrap()
            .last_opened,
        last_opened
    );
    routes.detach_window("repair");
    assert!(routes.window("repair").is_none());
    server.kill().await.unwrap();
}

async fn exercise_prepared_client_route(root: &Path, binary: &Path) {
    use local::LocalHostIntent::{ExplicitStart, JoinOnly};
    use local::RegisteredLocalOpening;

    let config = svode_core::runtime::device::config_dir().unwrap();
    let initial_registry = registry::read(&config).unwrap();
    let routes = RemoteRoutes::client_only_with_executable(config.clone(), binary.to_path_buf());
    let host = routes
        .local_host(routes.local_start_intent().unwrap())
        .await
        .unwrap();
    let identity = host.call("get_git_identity", json!({})).await.unwrap();
    assert_eq!(identity["global"]["name"], "Local Route Fixture");
    assert_eq!(identity["global"]["email"], "route@example.invalid");
    // No project is selected and the explicit host operation needs no
    // project window. It cannot take a project operation by accident.
    assert!(routes.window("first").is_none());
    assert!(matches!(
        host.call(
            "read_page",
            json!({"space":root.join("first"),"path":"README.md"})
        )
        .await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        routes.route_call("first", "get_git_identity", &json!({})),
        Err(RuntimeError::AddressDenied)
    ));
    assert_eq!(registry::read(&config).unwrap(), initial_registry);
    for folder in ["first", "second"] {
        assert!(!root.join(folder).join(".svode/index.db").exists());
    }

    let foreign_address = ProjectAddress {
        machine_id: uuid::Uuid::new_v4(),
        project_id: "copy-1".into(),
    };
    let foreign = routes.prepare_copy(
        foreign_address,
        Arc::new(|| panic!("an explicit local host action must not connect the remote window")),
    );
    let remote = routes.project_copy(&foreign).unwrap();
    routes.bind("remote", remote.clone());
    assert!(matches!(
        routes
            .open_local_project(
                "foreign",
                routes.local_host(JoinOnly).await.unwrap(),
                PathBuf::from(&foreign)
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let missing = root.join("missing");
    assert!(matches!(
        routes.open_local_project("missing", routes.local_host(JoinOnly).await.unwrap(), missing.clone()).await,
        Err(RuntimeError::Operation { code, .. })
            if code == "io" || code == "project_startup_unverified"
    ));
    assert!(!missing.exists());
    assert!(routes.window("missing").is_none());
    assert_eq!(registry::read(&config).unwrap(), initial_registry);
    let other = RemoteRoutes::client_only(config.clone());
    assert!(matches!(
        other
            .open_local_project(
                "wrong-control",
                routes.local_host(JoinOnly).await.unwrap(),
                root.join("first")
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));

    let alias = root.join("alias");
    let second_path = root.join("second");
    let first_address = host.address("copy-1".into());
    let RegisteredLocalOpening::Opened { route: first, .. } = routes
        .open_local_registered_project("first", host, first_address, false)
        .await
        .unwrap()
    else {
        panic!("valid registered selection must hydrate");
    };
    let second_address = ProjectAddress {
        machine_id: first.machine_id(),
        project_id: "copy-2".into(),
    };
    let RegisteredLocalOpening::Opened {
        route: second,
        project: snapshot,
    } = routes
        .open_local_registered_project(
            "second",
            routes.local_host(JoinOnly).await.unwrap(),
            second_address.clone(),
            false,
        )
        .await
        .unwrap()
    else {
        panic!("valid registered selection must hydrate");
    };
    assert_eq!(snapshot.id, "copy-2");
    assert_eq!(Path::new(&snapshot.path), second_path);
    assert_eq!(registry::read(&config).unwrap(), initial_registry);
    assert!(!first.is_external() && !second.is_external());
    assert_eq!(first.machine_id(), second.machine_id());
    assert_eq!(first.address.project_id, "copy-1");
    assert_eq!(second.address.project_id, "copy-2");
    assert_eq!(
        first.connect().await.unwrap().hello().instance_id,
        second.connect().await.unwrap().hello().instance_id
    );
    assert!(matches!(&first.placement, ProjectPlacement::Local { .. }));
    assert!(matches!(&second.placement, ProjectPlacement::Local { .. }));

    let first_read = json!({"space": alias.join("notes"), "path": "note.md"});
    let second_read = json!({"space": second_path.join("notes"), "path": "note.md"});
    let a = routes
        .route_call("first", "read_page", &first_read)
        .unwrap()
        .unwrap();
    let b = routes
        .route_call("second", "read_page", &second_read)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&a, &first));
    assert!(Arc::ptr_eq(&b, &second));
    assert_eq!(
        call(&a, "read_page", first_read.clone()).await["body"],
        "Local first\n"
    );
    assert_eq!(
        call(&b, "read_page", second_read.clone()).await["body"],
        "Local second\n"
    );
    assert_eq!(
        call(&first, "get_repo_identity", json!({"repoPath": alias})).await["effective"]["email"],
        "route@example.invalid"
    );
    for (window, params) in [
        ("first", second_read.clone()),
        ("second", first_read.clone()),
        ("empty", first_read.clone()),
        ("remote", first_read.clone()),
        ("first", json!({"space":foreign,"path":"note.md"})),
    ] {
        assert!(matches!(
            routes.route_call(window, "read_page", &params),
            Err(RuntimeError::AddressDenied)
        ));
    }
    // Explicit host identity still refers to our local installation, not
    // whichever project route is selected.
    assert!(matches!(
        routes.route_call("remote", "get_git_identity", &json!({})),
        Err(RuntimeError::AddressDenied)
    ));
    assert_eq!(
        routes
            .local_host(JoinOnly)
            .await
            .unwrap()
            .call("get_git_identity", json!({}))
            .await
            .unwrap()["global"]["name"],
        "Local Route Fixture"
    );
    assert_eq!(
        fs::read_to_string(root.join("first/notes/note.md")).unwrap(),
        "Local first\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("second/notes/note.md")).unwrap(),
        "Local second\n"
    );
    // Provision new storage on the local host even while a remote window
    // exists. Preserve the returned registration ID for subsequent actions.
    let provision = routes.local_host(JoinOnly).await.unwrap();
    let new_path = root.join("created");
    assert_eq!(
        provision
            .provisioning_call("project_target_exists", json!({"path":new_path}), None)
            .await
            .unwrap(),
        false
    );
    let created = provision
        .provisioning_call(
            "create_project",
            json!({"name":"Created", "icon":"", "description":null, "path":new_path}),
            None,
        )
        .await
        .unwrap();
    let created_address = ProjectAddress {
        machine_id: first.machine_id(),
        project_id: created["id"].as_str().unwrap().into(),
    };
    // Explicit registered selection records the exact ID; Home activation
    // above did not. Reopening an already served copy has no new index job.
    let RegisteredLocalOpening::Opened {
        route: opened_route,
        project: selected,
    } = routes
        .open_local_registered_project(
            "second-open",
            routes.local_host(JoinOnly).await.unwrap(),
            second_address.clone(),
            true,
        )
        .await
        .unwrap()
    else {
        panic!("valid registered selection must hydrate");
    };
    assert_eq!(selected.id, second_address.project_id);
    assert_eq!(
        registry::read(&config).unwrap().last_active,
        Some(selected.id)
    );
    // A same-ID explicit reopen must not replace the source generation or
    // lose the already installed interests. Last-view remains the shared
    // registry field and invalid IDs cannot become launch preferences.
    use svode_core::project::registry::LastView;
    let prefs = routes.local_host(JoinOnly).await.unwrap();
    let generation = opened_route.state.lock().await.session.generation();
    let RegisteredLocalOpening::Opened { route: reused, .. } = routes
        .open_local_registered_project(
            "second-open",
            routes.local_host(JoinOnly).await.unwrap(),
            second_address.clone(),
            true,
        )
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(Arc::ptr_eq(&opened_route, &reused));
    assert_eq!(reused.state.lock().await.session.generation(), generation);
    prefs
        .write_last_view(LastView::Project {
            project_id: "copy-2".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        prefs.last_view().await.unwrap().last_view,
        Some(LastView::Project {
            project_id: "copy-2".into()
        })
    );
    assert_eq!(
        registry::read(&config).unwrap().last_view,
        prefs.last_view().await.unwrap().last_view
    );
    assert!(matches!(
        prefs
            .write_last_view(LastView::Project {
                project_id: "not-registered".into()
            })
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    prefs.write_last_view(LastView::Home).await.unwrap();
    assert_eq!(
        prefs.last_view().await.unwrap().last_view,
        Some(LastView::Home)
    );
    assert!(matches!(
        provision.provisioning_call("delete_project", json!({"id":created_address.project_id,"hostAddress":second_address,"deleteFiles":false}),None).await,
        Err(RuntimeError::AddressDenied)
    ));
    // The new project remains unserved: registration itself must not open
    // index stores. Its exact removal cannot race its own index startup.
    assert!(!new_path.join(".svode/index.db").exists());
    provision
        .provisioning_call(
            "delete_project",
            json!({"id":created_address.project_id,"deleteFiles":true}),
            None,
        )
        .await
        .unwrap();
    provision
        .check_local_removal(&created_address, Some(&new_path))
        .await
        .unwrap();
    assert!(!new_path.exists());
    assert!(routes.window("second-open").is_some());
    routes.detach_window("second-open");
    assert!(opened_route.live().is_err());

    // Clone progress follows the retained host connection. Disposing the
    // presentation sink is not a cancellation or replay of accepted work.
    let clone_path = root.join("adapter-clone");
    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
    let progress = svode_runtime::stream::Stream::new(move |message| {
        let _ = send.send(serde_json::from_str::<Value>(&message).unwrap());
        false
    });
    let cloned=provision.provisioning_call(
        "project_clone",
        json!({"url":format!("file://{}",root.join("first").display()),"targetPath":clone_path,"progressId":null}),
        Some(&progress),
    ).await.unwrap();
    assert_eq!(receive.try_recv().unwrap()["spacePath"], json!(clone_path));
    assert_eq!(
        fs::read_to_string(clone_path.join("notes/note.md")).unwrap(),
        "Local first\n"
    );
    assert_ne!(cloned["id"], first.address.project_id);

    routes
        .retain_local_home(
            routes.local_start_intent().unwrap(),
            &crate::mcp::active::ActiveProjectState::new(),
            |_| {},
        )
        .await
        .unwrap();
    let home = routes.retained_local_home().await.unwrap();
    let second_generation = second.state.lock().await.session.generation();
    routes
        .retry_prepared_route(
            "second",
            &second,
            routes.local_host(JoinOnly).await.unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        second.state.lock().await.session.generation(),
        second_generation
    );
    // Normal client exit is not Stop. A separately held observer still
    // reaches the same server after all client-window and Home routes retire.
    routes.begin_client_exit();
    routes.detach_local_home().await;
    assert!(routes.window("first").is_none());
    assert!(first.live().is_err());
    assert!(second.live().is_err());
    assert!(remote.live().is_err());
    assert!(home.list_registered_projects().await.is_err());
    assert!(routes.local_start_intent().is_err());
    assert!(matches!(
        routes.local_host(ExplicitStart(binary)).await,
        Err(RuntimeError::RuntimeUnavailable)
    ));
    assert_eq!(
        provision.call("get_git_identity", json!({})).await.unwrap()["global"]["name"],
        "Local Route Fixture"
    );
}
