mod admission;
mod copies;
use super::*;

use std::fs;
use std::os::unix::fs::symlink;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Map;

use svode_core::project::{registry, scaffold};
use tokio::process::{Child, Command};

struct InstalledProcess {
    binary: PathBuf,
    home: PathBuf,
    config: PathBuf,
    data: PathBuf,
    project: PathBuf,
}

impl InstalledProcess {
    fn spawn(&self) -> Child {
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
    identity: &Arc<RuntimeHost>,
    owner: &LocalOwner,
    project: &RegistryEntry,
    routes: &RemoteRoutes,
) -> Arc<RemoteProject> {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let path = PathBuf::from(&project.path);
            let gate = owner.clone();
            let running = tokio::task::spawn_blocking(move || {
                matches!(gate.project_owner(&path), Ok(Some(owner)) if owner.placement == Placement::Standalone)
            }).await.unwrap();
            if running && let Ok(Opening::Remote(remote)) =
                open_with_owner(identity.clone(), owner.clone(), project, Some(routes)).await
            {
                return remote;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }).await.unwrap()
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
    let owner = LocalOwner::embedded(&root).unwrap();
    let entry = registry::find(&services, "external").unwrap().unwrap();
    let local_entry = registry::find(&services, "embedded").unwrap().unwrap();
    let routes = RemoteRoutes::default();
    let mut process = installed.spawn();
    let remote = open_remote(&root, &owner, &entry, &routes).await;
    routes.bind("main", remote.clone());
    assert!(remote.connection_status(&entry.path).is_none());
    assert!(matches!(
        open_with_owner(root.clone(), owner.clone(), &local_entry, Some(&routes))
            .await
            .unwrap(),
        Opening::Embedded(_)
    ));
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
        svode_runtime::inspect_operation(name, params, |target, metadata| {
            routes.for_call(window, &target, metadata)
        })
        .unwrap()
    };
    assert!(route("main", "read_page", &read_params).unwrap().is_some());
    assert!(matches!(
        route("other", "read_page", &read_params),
        Err(RuntimeError::CapabilityUnavailable)
    ));
    assert!(
        route(
            "other",
            "read_page",
            &json!({"space": local, "path": "note.md"})
        )
        .unwrap()
        .is_none()
    );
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
    let relay = remote.connect(None).await.unwrap();
    let instance = relay.hello().instance_id;
    let second = open_remote(&root, &owner, &entry, &RemoteRoutes::default()).await;
    call(&second, "watch_space", json!({ "space": child })).await;
    let second_relay = second.connect(None).await.unwrap();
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
                    svode_runtime::channel::ClientHello {
                        client_class: svode_runtime::channel::ClientClass::Desktop,
                        build: "external-activity-test".into(),
                        generations: svode_runtime::channel::SUPPORTED_GENERATIONS,
                    },
                )
                .await
                .map_err(Into::into)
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
    external.connect(None).await.unwrap().disconnect();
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
    let relay = remote.connect(None).await.unwrap();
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
            .check_page_creation(
                json!({ "space": child, "parentPath": null, "title": "Recovered once" }),
                key
            )
            .await
            .unwrap(),
        accepted
    );
    let version = call(&remote, "read_page", read_params.clone()).await["source_version"].clone();
    let lost = Map::from_iter([
        ("path".into(), json!("note.md")),
        ("content".into(), json!("Read back after loss\n")),
        ("sourceVersion".into(), version),
    ]);
    let previous = remote.connect(None).await.unwrap();
    previous
        .call(wire_target.clone(), "write_page_body", lost.clone())
        .await
        .unwrap();
    previous.disconnect();
    assert!(remote.recover_body(wire_target.clone(), lost).await.is_ok());

    process.kill().await.unwrap();
    assert!(routes.separate(&actual.canonicalize().unwrap()));
    call(&remote, "unwatch_space", json!({ "space": child })).await;
    assert!(remote.state.lock().await.watches.is_empty());
    assert!(matches!(
        remote.call("read_page", read_params.clone(), None).await,
        Err(RuntimeError::RuntimeUnavailable)
    ));
    let mut process = installed.spawn();
    loop {
        if let Ok(client) = remote.connect(None).await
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
    assert!(routes.separate(&actual.canonicalize().unwrap()));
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
    assert!(matches!(
        open_with_owner(root.clone(), owner.clone(), &entry, Some(&routes))
            .await
            .unwrap(),
        Opening::Embedded(_)
    ));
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
            json!({"session": session}),
            Some(stream),
        )
        .await
        .unwrap();
    (id, receive)
}
