//! Prepared local route parity against the real owner process. The only
//! synthetic dependency is an ACP provider with a private fixture store.
use super::*;
use local::LocalHostIntent::JoinOnly;
use svode_agents::{custom::CustomAgentDefinition, host::AgentSetupHost};
use svode_core::agent_adapters::AgentAdapterKind;
use svode_runtime::stream::Stream;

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

async fn routed(
    routes: &RemoteRoutes,
    window: &str,
    operation: &str,
    params: Value,
) -> Result<Value, RuntimeError> {
    let route = routes.route_call(window, operation, &params)?.unwrap();
    route.call(operation, params, None).await
}

async fn subscribe(
    routes: &RemoteRoutes,
    window: &str,
    session: &Value,
) -> Result<(Value, tokio::sync::mpsc::UnboundedReceiver<Value>), RuntimeError> {
    let params = json!({"session":session,"delegation":true});
    let route = routes
        .route_call(window, "agent_runtime_subscribe", &params)?
        .unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let subscription = route
        .call(
            "agent_runtime_subscribe",
            params,
            Some(Stream::new(move |value| {
                tx.send(serde_json::from_str(&value).unwrap()).is_ok()
            })),
        )
        .await?;
    Ok((subscription, rx))
}

async fn until(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let event = events
                .recv()
                .await
                .expect("activity/signal stream retained");
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .expect("matching host activity/signal")
}

async fn reconnect_activity_and_queue(
    route: &Arc<RemoteProject>,
    project: &Path,
    session: &Value,
    messages: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
) {
    let (tx, mut changes) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let interest = route
        .call(
            "agent_runtime_queue_snapshot",
            json!({"projectPath":project,"session":session}),
            Some(Stream::new(move |value| {
                tx.send(serde_json::from_str(&value).unwrap()).is_ok()
            })),
        )
        .await
        .unwrap();
    until(&mut changes, |v| v["type"] == "changed").await;
    let previous = route.connect().await.unwrap();
    previous.disconnect();
    // This owner sends an atomic snapshot instead of replaying missed deltas.
    let restored = until(messages, |v| v["type"] == "snapshot").await;
    assert_eq!(restored["value"]["session"], *session);
    assert!(restored.to_string().contains("Before disconnect."));
    until(&mut changes, |v| v["type"] == "changed").await;
    let current = route.connect().await.unwrap();
    assert!(!Arc::ptr_eq(&previous, &current));
    assert_eq!(previous.hello().instance_id, current.hello().instance_id);
    route
        .call(
            "agent_runtime_unsubscribe",
            json!({"subscription":interest}),
            None,
        )
        .await
        .unwrap();
}

fn package() -> tauri::PackageInfo {
    tauri::PackageInfo {
        name: "prepared session fixture".into(),
        version: env!("CARGO_PKG_VERSION").parse().unwrap(),
        authors: "",
        description: "",
        crate_name: "",
    }
}

// Keep one real subscription from the caller and vary the other three
// slots on the same connection, as when Peek overlaps the main chat.
async fn overlapping_session_images(
    routes: Arc<RemoteRoutes>,
    session: Value,
    requests: [Value; 2],
    pdf: String,
) {
    let route = routes.window("first").unwrap();
    let issue = |request| async {
        let value = route
            .call("content_source_session_issue", request, None)
            .await
            .unwrap();
        assert_eq!(value["mimeType"], "image/png");
        value["capabilityToken"].as_str().unwrap().to_owned()
    };
    let revoked = issue(requests[0].clone()).await;
    let [first, second] = requests;
    let first = issue(first).await;
    let second = issue(second).await;
    let mut extra = Vec::new();
    for _ in 0..3 {
        extra.push(subscribe(&routes, "first", &session).await.unwrap());
    }
    // Non-images retain immediate backpressure. Images may wait for a
    // slot, but releasing their exact token must interrupt that wait.
    assert!(matches!(
        route.read_session_content(&pdf, false, None).await,
        Err(RuntimeError::TransportBusy)
    ));
    let pending = route.read_session_content(&revoked, false, None);
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut pending)
            .await
            .is_err()
    );
    route.release_content_token(&revoked);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap(),
        Err(RuntimeError::AddressDenied)
    ));
    let images = async {
        tokio::try_join!(
            route.read_session_content(&first, false, None),
            route.read_session_content(&second, false, None),
        )
    };
    tokio::pin!(images);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut images)
            .await
            .is_err()
    );
    let unsubscribe = |id| {
        routed(
            &routes,
            "first",
            "agent_runtime_unsubscribe",
            json!({"subscription": id}),
        )
    };
    unsubscribe(extra.pop().unwrap().0).await.unwrap();
    let (left, right) = images.await.unwrap();
    assert_eq!(left.2, session_png(1));
    assert_eq!(right.2, session_png(2));
    for (id, _) in extra {
        unsubscribe(id).await.unwrap();
    }
}

fn session_png(width: u32) -> Vec<u8> {
    let mut image = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    image.extend_from_slice(&width.to_be_bytes());
    image.extend_from_slice(&32u32.to_be_bytes());
    image.extend_from_slice(&[8, 6, 0, 0, 0]);
    image
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_session_context_and_actor_routes_share_exact_host_owners() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(125), exercise(binary))
        .await
        .expect("prepared local session and actor fixture");
}

async fn exercise(binary: PathBuf) {
    let fixture = tempfile::Builder::new()
        .prefix("sv-session-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let home = root.join("home");
    let config = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/svode-test")
    } else {
        home.join("config/svode-test")
    };
    let data = if cfg!(target_os = "macos") {
        config.clone()
    } else {
        home.join("data/svode-test")
    };
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&data).unwrap();
    let actual = root.join("actual");
    let alias = root.join("alias");
    let other = root.join("other");
    let make = |project: &Path, text: &str| {
        scaffold::scaffold(project, "Copy", "", "", scaffold::Storage::Own).unwrap();
        let child = project.join("notes");
        scaffold::scaffold(&child, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
        let id = scaffold::connect_child(project, "notes", "Notes", "", None)
            .unwrap()
            .id;
        let skill = project.join(".agents/skills/demo");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: demo\ndescription: Synthetic context\n---\n{text}\n"),
        )
        .unwrap();
        fs::write(skill.join("notes.md"), text).unwrap();
        fs::write(child.join("AGENTS.md"), text).unwrap();
        git(&home, project, &["init", "-q"]);
        git(
            &home,
            project,
            &["config", "user.name", "Fixture contributor"],
        );
        git(
            &home,
            project,
            &["config", "user.email", "fixture@example.invalid"],
        );
        git(&home, project, &["add", "."]);
        git(&home, project, &["commit", "-qm", "Fixture"]);
        id
    };
    let space_id = make(&actual, "First physical source");
    make(&other, "Other physical source");
    fs::copy(
        actual.join(".svode/config.json"),
        other.join(".svode/config.json"),
    )
    .unwrap();
    symlink(&actual, &alias).unwrap();
    registry::add(&config, "first", alias.to_str().unwrap()).unwrap();
    registry::add(&config, "other", other.to_str().unwrap()).unwrap();
    let personal = root.join("personal");
    fs::create_dir_all(&personal).unwrap();
    fs::write(personal.join("Report.pdf"), b"%PDF Personal session bytes").unwrap();
    fs::write(personal.join("first.png"), session_png(1)).unwrap();
    fs::write(personal.join("second.png"), session_png(2)).unwrap();
    fs::write(personal.join("view.html"), "<p>Personal session HTML</p>").unwrap();
    fs::write(personal.join("unsupported.dat"), b"No renderer preview").unwrap();
    fs::create_dir(personal.join("folder")).unwrap();
    let provider_store = root.join("agent-store");
    let fake = root.join("fixture-acp");
    svode_testkit::write_executable(&fake, include_str!("fixtures/session-agent.py")).unwrap();
    let setup = AgentSetupHost::new(&data, config.clone());
    for adapter in AgentAdapterKind::ALL {
        setup.set_choice(adapter.as_str(), false).unwrap();
    }
    let agent = setup
        .add_custom_agent(
            CustomAgentDefinition {
                name: "Session fixture".into(),
                command: fake.to_str().unwrap().into(),
                args: vec![provider_store.to_str().unwrap().into()],
                env: Default::default(),
            },
            false,
        )
        .unwrap()
        .0
        .id
        .agent_id()
        .as_str()
        .to_owned();
    drop(setup);
    let mut process = InstalledProcess {
        binary,
        home: home.clone(),
        config: config.clone(),
        data,
        project: actual.clone(),
    }
    .spawn();
    let routes = Arc::new(RemoteRoutes::client_only(config));
    let host = tokio::time::timeout(Duration::from_secs(15), async {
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
    let first = routes
        .open_local_project("first", host, alias.clone())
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
    let remote_other = routes
        .open_local_project(
            "other",
            routes.local_host(JoinOnly).await.unwrap(),
            other.clone(),
        )
        .await
        .unwrap();
    assert_eq!(first.address, reader.address);
    assert_ne!(first.address, remote_other.address);
    let child = alias.join("notes");
    let actual_child = actual.join("notes");
    let other_child = other.join("notes");
    let call = |operation, params| routed(&routes, "first", operation, params);
    let read = |operation, params| routed(&routes, "reader", operation, params);
    let wrong = |operation, params| routed(&routes, "other", operation, params);
    let mut channels = Vec::new();
    for (route, project, space) in [
        (&first, &alias, &child),
        (&reader, &actual, &actual_child),
        (&remote_other, &other, &other_child),
    ] {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let relay = route.clone();
        let task = tokio::spawn(async move {
            relay
                .relay_signals(|value| {
                    let _ = tx.send(value);
                })
                .await;
        });
        // Actor catalog notifications are project-scoped (not Space signals).
        route
            .set_interest(
                SignalScope::Project {
                    project: project.to_string_lossy().into_owned(),
                },
                true,
            )
            .await
            .unwrap();
        for path in [project, space] {
            route
                .set_interest(
                    SignalScope::Space {
                        project: project.to_string_lossy().into_owned(),
                        space: path.to_string_lossy().into_owned(),
                    },
                    true,
                )
                .await
                .unwrap();
            route
                .call("watch_space", json!({"space":path,"watchFiles":true}), None)
                .await
                .unwrap();
        }
        channels.push((task, rx));
    }
    // No selected project (Settings/Home) still names the actual host for
    // the explicit startup check. No implicit host startup was involved.
    let checked = routes
        .try_host_settings(
            "home",
            "agent_runtime_check",
            &json!({"agent":agent}),
            None,
            &package(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(checked["state"], "ready", "{checked}");
    assert!(
        routes
            .route_call("home", "agent_sessions_hold_catalog", &json!({}))
            .is_err()
    );
    let catalog_hold = call("agent_sessions_hold_catalog", json!({}))
        .await
        .unwrap();
    call("agent_sessions_raise_catalog", json!({}))
        .await
        .unwrap();
    let draft = call(
        "agent_runtime_hold_draft",
        json!({"agent":agent,"cwd":child,"projectPath":alias}),
    )
    .await
    .unwrap();
    let hold = draft["hold"].as_u64().unwrap();
    let catalog = call("agent_sessions_list", json!({"projectPath":alias}))
        .await
        .unwrap();
    assert!(
        catalog["sessions"].as_array().unwrap().is_empty(),
        "draft is not catalogue: {catalog}"
    );
    assert!(wrong("agent_runtime_start_session",json!({"agent":agent,"cwd":other_child,"projectPath":other,"hold":hold,"settings":[],"prompt":[{"type":"text","text":"Wrong scope"}]})).await.is_err());
    let started=call("agent_runtime_start_session",json!({"agent":agent,"cwd":child,"projectPath":alias,"hold":hold,"settings":[],"prompt":[{"type":"text","text":"First turn"}]})).await.unwrap();
    assert_eq!(started["outcome"], "started", "{started}");
    let session = started["session"].clone();
    let session_id = started["sessionId"].clone();
    let mut left = subscribe(&routes, "first", &session).await.unwrap();
    let mut right = subscribe(&routes, "reader", &session).await.unwrap();
    let initial = until(&mut left.1, |v| v["type"] == "snapshot").await;
    if !initial.to_string().contains("Before disconnect.") {
        until(&mut left.1, |v| {
            v.to_string().contains("Before disconnect.")
        })
        .await;
    }
    let snapshot = until(&mut right.1, |v| v["type"] == "snapshot").await;
    if !snapshot.to_string().contains("Before disconnect.") {
        until(&mut right.1, |v| {
            v.to_string().contains("Before disconnect.")
        })
        .await;
    }
    assert_eq!(snapshot["value"]["writer"], "acp");
    assert_eq!(snapshot["value"]["session"], session);
    reconnect_activity_and_queue(&reader, &actual, &session, &mut right.1).await;
    // Alias display paths cannot replace the exact recorded host source.
    let find_location = |event: &Value| -> Option<Value> {
        let mut items = event["value"]["items"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if event["value"]["change"] == "item" {
            items.push(event["value"]["value"].clone());
        }
        items.into_iter().find(|item| {
            item["locations"]
                .as_array()
                .is_some_and(|locations| !locations.is_empty())
        })
    };
    let tool = if let Some(item) = find_location(&initial) {
        item
    } else {
        find_location(&until(&mut left.1, |v| find_location(v).is_some()).await).unwrap()
    };
    assert_eq!(tool["locations"][0]["path"], json!(child.join("AGENTS.md")));
    assert_eq!(
        tool["locations"][0]["sourceRef"],
        json!(actual_child.join("AGENTS.md"))
    );
    let detail = call(
        "agent_runtime_detail",
        json!({"session":session,"itemId":tool["id"]}),
    )
    .await
    .unwrap();
    assert_eq!(detail["outcome"], "available", "{detail}");
    assert!(detail.to_string().contains("Synthetic detail"));
    let segment = &tool["media"][0];
    assert_eq!(segment["hasData"], true);
    let media = call(
        "agent_runtime_media",
        json!({"session":session,"itemId":tool["id"],"segmentId":segment["id"]}),
    )
    .await
    .unwrap();
    assert_eq!(media["outcome"], "available");
    assert_eq!(media["data"], "eA==");
    assert!(
        wrong(
            "agent_runtime_detail",
            json!({"session":session,"itemId":tool["id"]})
        )
        .await
        .is_err()
    );
    assert!(subscribe(&routes, "other", &session).await.is_err());
    assert!(
        wrong("agent_runtime_cancel", json!({"session":session}))
            .await
            .is_err()
    );
    assert!(
        read(
            "agent_runtime_prompt",
            json!({"session":session,"prompt":[{"type":"text","text":"Wrong duplicate"}]})
        )
        .await
        .is_err()
    );
    let list = call("agent_sessions_list", json!({"projectPath":alias}))
        .await
        .unwrap();
    let row = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == session_id)
        .expect("promoted host catalogue row");
    assert_eq!(list["projectPath"], json!(alias));
    assert_eq!(row["projectPath"], json!(alias));
    assert_eq!(row["spacePath"], json!(child));
    assert_eq!(row["spaceId"], space_id);
    assert_eq!(row["cwd"], json!(child));
    assert_eq!(row["owner"], list["owner"]);
    assert_eq!(row["runtime"]["acpSession"], session);
    assert!(
        wrong("agent_sessions_list", json!({"projectPath":other}))
            .await
            .unwrap()["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let listed = read(
        "agent_sessions_hot_status",
        json!({"projectPath":actual,"sessionIds":[session_id]}),
    )
    .await
    .unwrap();
    assert_eq!(listed["projectPath"], json!(actual));
    assert_eq!(listed["owner"], row["owner"]);
    // Exact own-session source outside the project. The prepared alias route
    // uses the original observation, not device path access or a copy search.
    let participant = row["owner"]["participantId"].clone();
    let session_source = |path: &Path, project: &Path| {
        json!({
            "projectPath":project, "session":session, "expectedParticipant":participant,
            "reference":{"kind":"activity","item":{"itemId":tool["id"],
                "selector":{"kind":"tool_location","path":path}}}
        })
    };
    let request = session_source(&personal.join("Report.pdf"), &alias);
    let source = first
        .call("content_source_session_issue", request.clone(), None)
        .await
        .unwrap();
    let token = source["capabilityToken"].as_str().unwrap();
    assert_eq!(source["displayName"], "Report.pdf");
    assert!(source["sourcePath"].is_null());
    assert_eq!(
        first
            .read_session_content(token, false, None)
            .await
            .unwrap()
            .2,
        b"%PDF Personal session bytes"
    );
    assert!(first.read_content(token, false, None).await.is_err());
    // Poll the additional route calls on their own task, outside the
    // already deep stack of the process fixture.
    tokio::spawn(overlapping_session_images(
        routes.clone(),
        session.clone(),
        [
            session_source(&personal.join("first.png"), &alias),
            session_source(&personal.join("second.png"), &alias),
        ],
        token.to_owned(),
    ))
    .await
    .unwrap();
    assert!(
        reader
            .read_session_content(token, false, None)
            .await
            .is_err()
    );
    assert!(
        remote_other
            .call(
                "content_source_session_issue",
                session_source(&personal.join("Report.pdf"), &other),
                None
            )
            .await
            .is_err()
    );
    let mut wrong_item = request.clone();
    wrong_item["reference"]["item"]["itemId"] = json!("nonexistent");
    assert!(
        first
            .call("content_source_session_issue", wrong_item, None)
            .await
            .is_err()
    );
    // A deliberate native open can use the same exact item proof even
    // when the media format cannot acquire a renderer preview descriptor.
    use svode_runtime::content_source::native::{NativePathProof, NativeSource};
    let unsupported = personal.join("unsupported.dat");
    let native_request = session_source(&unsupported, &alias);
    assert!(
        first
            .call("content_source_session_issue", native_request.clone(), None)
            .await
            .is_err()
    );
    let native_source = |request: &Value| NativeSource::SessionFile {
        session: serde_json::from_value(request["session"].clone()).unwrap(),
        reference: serde_json::from_value(request["reference"].clone()).unwrap(),
        expected_participant: serde_json::from_value(request["expectedParticipant"].clone())
            .unwrap(),
    };
    let proof = routes
        .native_source(
            "first",
            Some(alias.to_str().unwrap()),
            native_source(&native_request),
            0,
            |path| {
                assert_eq!(path, unsupported);
                assert_eq!(fs::read(path).unwrap(), b"No renderer preview");
                NativePathProof::inspect(path, false)
            },
        )
        .await
        .unwrap();
    let mut denied = native_request.clone();
    denied["reference"]["item"]["itemId"] = json!("other-item");
    assert!(
        routes
            .native_source(
                "first",
                Some(alias.to_str().unwrap()),
                native_source(&denied),
                0,
                |_| -> Result<(), RuntimeError> { panic!("wrong item handed off") }
            )
            .await
            .is_err()
    );
    let mut wrong_participant = native_request.clone();
    wrong_participant["expectedParticipant"] = json!(uuid::Uuid::new_v4());
    assert!(
        routes
            .native_source(
                "first",
                Some(alias.to_str().unwrap()),
                native_source(&wrong_participant),
                0,
                |_| -> Result<(), RuntimeError> { panic!("wrong owner handed off") }
            )
            .await
            .is_err()
    );
    let unobserved = session_source(&personal.join("unobserved.dat"), &alias);
    fs::write(personal.join("unobserved.dat"), b"other file").unwrap();
    assert!(
        routes
            .native_source(
                "first",
                Some(alias.to_str().unwrap()),
                native_source(&unobserved),
                0,
                |_| -> Result<(), RuntimeError> { panic!("unobserved path handed off") }
            )
            .await
            .is_err()
    );
    assert!(
        routes
            .native_source(
                "other",
                Some(other.to_str().unwrap()),
                native_source(&native_request),
                0,
                |_| -> Result<(), RuntimeError> { panic!("other copy handed off") }
            )
            .await
            .is_err()
    );
    fs::write(&unsupported, b"Changed after proof").unwrap();
    assert!(proof.require_current().is_err());
    let folder = personal.join("folder");
    let directory = session_source(&folder, &alias);
    assert_eq!(
        routes
            .native_source(
                "first",
                Some(alias.to_str().unwrap()),
                native_source(&directory),
                0,
                |path| {
                    assert!(path.is_dir());
                    Ok(path.to_path_buf())
                }
            )
            .await
            .unwrap(),
        folder
    );
    let html_request = session_source(&personal.join("view.html"), &alias);
    assert_eq!(
        first
            .call(
                "content_source_session_html_preview",
                html_request.clone(),
                None
            )
            .await
            .unwrap(),
        true
    );
    let html = first
        .call("content_source_session_web_issue", html_request, None)
        .await
        .unwrap();
    let html_token = html["capabilityToken"].as_str().unwrap();
    assert!(
        first
            .read_session_content(html_token, false, None)
            .await
            .is_err()
    );
    let (_, body) = first
        .web_resource(
            html_token,
            "",
            svode_runtime::content_source::web::Theme::Dark,
            false,
        )
        .await
        .unwrap();
    let (mut stream, _permit, _cancel) = body.unwrap();
    let mut bytes = Vec::new();
    while let Some(block) = stream.read().await.unwrap() {
        bytes.extend(block);
    }
    assert!(String::from_utf8_lossy(&bytes).contains("Personal session HTML"));
    drop(stream);
    drop(_permit);
    fs::write(personal.join("Report.pdf"), b"%PDF Personal updated bytes").unwrap();
    assert!(
        first
            .read_session_content(token, false, None)
            .await
            .is_err()
    );
    let fresh = first
        .call("content_source_session_issue", request, None)
        .await
        .unwrap();
    let fresh_token = fresh["capabilityToken"].as_str().unwrap();
    assert_eq!(
        first
            .read_session_content(fresh_token, false, None)
            .await
            .unwrap()
            .2,
        b"%PDF Personal updated bytes"
    );
    // Close the initiating renderer; the live turn belongs to server and
    // the surviving exact route sees the same activity (no duplicate prompt).
    routes.detach_window("first");
    assert!(
        first
            .read_session_content(fresh_token, false, None)
            .await
            .is_err()
    );
    fs::write(provider_store.join("release"), []).unwrap();
    until(&mut right.1, |v| {
        v.to_string().contains("After disconnect.")
    })
    .await;
    until(&mut right.1, |v| {
        v["value"]["change"] == "turn" && v["value"]["value"]["phase"] == "none"
    })
    .await;
    let reopened = routes
        .open_local_project(
            "first",
            routes.local_host(JoinOnly).await.unwrap(),
            alias.clone(),
        )
        .await
        .unwrap();
    assert_eq!(first.address, reopened.address);
    assert_eq!(
        reader.connect().await.unwrap().hello().instance_id,
        reopened.connect().await.unwrap().hello().instance_id
    );
    let opening = call(
        "agent_runtime_open_session",
        json!({"projectPath":alias,"sessionId":session_id,"intent":"read","settings":[]}),
    )
    .await
    .unwrap();
    assert_eq!(opening["outcome"], "opened", "{opening}");
    assert_eq!(opening["session"], session);
    assert!(
        call(
            "agent_runtime_prompt",
            json!({"session":session,"prompt":[{"type":"text","text":"Ask for permission"}]})
        )
        .await
        .is_ok()
    );
    let pending = until(&mut right.1, |v| {
        v["value"]["change"] == "pending" && v["value"]["value"]["state"] == "pending"
    })
    .await["value"]["value"]["id"]
        .clone();
    let answer = json!({"session":session,"interaction":pending,"answer":{"type":"option","optionId":"allow"}});
    assert!(wrong("agent_runtime_answer", answer.clone()).await.is_err());
    assert_eq!(
        read("agent_runtime_answer", answer.clone()).await.unwrap()["outcome"],
        "accepted"
    );
    assert_eq!(
        call("agent_runtime_answer", answer).await.unwrap()["outcome"],
        "not_pending"
    );
    until(&mut right.1, |v| {
        v.to_string().contains("Permission answered.")
    })
    .await;
    until(&mut right.1, |v| {
        v["value"]["change"] == "turn" && v["value"]["value"]["phase"] == "none"
    })
    .await;
    call(
        "agent_runtime_set_setting",
        json!({"session":session,"value":{"setting":"mode","value":"review"}}),
    )
    .await
    .unwrap();
    until(&mut right.1, |v| {
        v["value"]["change"] == "settings" && v.to_string().contains("review")
    })
    .await;
    let decl = routes
        .try_host_settings(
            "home",
            "agent_runtime_last_declarations",
            &json!({"agent":agent}),
            None,
            &package(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(decl.is_array());
    call(
        "agent_runtime_prompt",
        json!({"session":session,"prompt":[{"type":"text","text":"Cancel this turn"}]}),
    )
    .await
    .unwrap();
    until(&mut right.1, |v| {
        v.to_string().contains("Waiting for cancellation.")
    })
    .await;
    read("agent_runtime_cancel", json!({"session":session}))
        .await
        .unwrap();
    until(&mut right.1, |v| {
        v["value"]["change"] == "turn" && v["value"]["value"]["phase"] == "none"
    })
    .await;
    read("agent_runtime_unsubscribe", json!({"subscription":right.0}))
        .await
        .unwrap();
    call("agent_runtime_release_session", json!({"session":session}))
        .await
        .unwrap();
    let opening = call(
        "agent_runtime_open_session",
        json!({"projectPath":alias,"sessionId":session_id,"intent":"read","settings":[]}),
    )
    .await
    .unwrap();
    // Custom ACP has no provider-specific evidence for a new read-only
    // replay. The existing owner must keep its fail-closed confirmation
    // outcome, but the retained history stays readable without a writer.
    assert_eq!(opening["outcome"], "confirmation_required", "{opening}");
    let mut history = subscribe(&routes, "first", &session).await.unwrap();
    let snapshot = until(&mut history.1, |v| v["type"] == "snapshot").await;
    assert_eq!(
        snapshot["value"]["writer"], "none",
        "read-only history: {snapshot}"
    );
    assert!(snapshot["value"]["history"]["available"].as_bool().unwrap());
    let saved = call("agent_sessions_list_saved", json!({"projectPath":alias}))
        .await
        .unwrap();
    assert_eq!(saved["projectPath"], json!(alias));
    assert!(
        saved["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == session_id)
    );
    let log = fs::read_to_string(provider_store.join("events")).unwrap();
    assert_eq!(
        log.lines()
            .filter(|l| l.starts_with("prompt:"))
            .collect::<Vec<_>>(),
        vec![
            "prompt:First turn",
            "prompt:Ask for permission",
            "prompt:Cancel this turn"
        ]
    );
    assert!(log.contains("cancel\n"));
    call(
        "agent_runtime_unsubscribe",
        json!({"subscription":history.0}),
    )
    .await
    .unwrap();
    // The old hold ids are connection-owned. A new route cannot release
    // anything on another instance/channel; closing old route released them.
    call(
        "agent_sessions_release_catalog",
        json!({"hold":catalog_hold}),
    )
    .await
    .unwrap();
    call("agent_runtime_release_draft", json!({"hold":hold}))
        .await
        .unwrap();

    let ctx = call(
        "agent_context_get_items",
        json!({"projectPath":alias,"spacePath":child}),
    )
    .await
    .unwrap();
    assert_eq!(ctx["projectRoot"], json!(alias));
    assert_eq!(ctx["targetRoot"], json!(child));
    assert_eq!(ctx["machineId"], row["owner"]["machineId"]);
    assert_eq!(ctx["participantId"], row["owner"]["participantId"]);
    let skill = ctx["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "skill" && item["name"] == "demo")
        .unwrap();
    let handle = skill["id"].clone();
    assert!(
        read(
            "agent_context_list_skill_files",
            json!({"itemId":handle,"path":""})
        )
        .await
        .is_err()
    );
    assert!(
        wrong(
            "agent_context_read_skill_file",
            json!({"itemId":handle,"path":"notes.md"})
        )
        .await
        .is_err()
    );
    let files = call(
        "agent_context_list_skill_files",
        json!({"itemId":handle,"path":""}),
    )
    .await
    .unwrap();
    assert!(
        files["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "notes.md")
    );
    assert_eq!(
        call(
            "agent_context_read_skill_file",
            json!({"itemId":handle,"path":"notes.md"})
        )
        .await
        .unwrap()["markdown"],
        "First physical source"
    );
    let wrong_ctx = wrong(
        "agent_context_refresh_items",
        json!({"projectPath":other,"spacePath":other_child}),
    )
    .await
    .unwrap();
    let wrong_handle = wrong_ctx["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "skill" && item["name"] == "demo")
        .unwrap()["id"]
        .clone();
    assert_ne!(handle, wrong_handle);
    assert!(
        wrong(
            "agent_context_read_skill_file",
            json!({"itemId":handle,"path":"notes.md"})
        )
        .await
        .is_err()
    );
    assert_eq!(
        wrong(
            "agent_context_read_skill_file",
            json!({"itemId":wrong_handle,"path":"notes.md"})
        )
        .await
        .unwrap()["markdown"],
        "Other physical source"
    );
    fs::write(actual_child.join("AGENTS.md"), "Externally changed Context").unwrap();
    let signal = until(&mut channels[1].1, |v| v["name"] == "agent-context:changed").await;
    assert_eq!(signal["payload"]["projectPath"], json!(actual));
    let refreshed = call(
        "agent_context_refresh_items",
        json!({"projectPath":alias,"spacePath":child}),
    )
    .await
    .unwrap();
    assert!(refreshed.to_string().contains("Externally changed Context"));
    let actor_scope = json!({"projectPath":alias,"spacePath":alias});
    let refreshed = call("actors_refresh_catalog", json!({"spacePath":alias}))
        .await
        .unwrap();
    assert!(refreshed.to_string().contains("fixture@example.invalid"));
    let activity = call(
        "actors_get_activity",
        json!({"spacePath":alias,"canonicalEmail":"fixture@example.invalid"}),
    )
    .await
    .unwrap();
    assert_eq!(activity["repositoryId"], refreshed["repositoryId"]);
    assert!(
        !call("refresh_actors", json!({"spacePath":alias}))
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
    let actors = call("actors_get_catalog", json!({"spacePath":alias}))
        .await
        .unwrap();
    assert!(actors.to_string().contains("fixture@example.invalid"));
    let candidates = call("list_actors", json!({"spacePath":alias,"allTime":true}))
        .await
        .unwrap();
    assert!(!candidates.as_array().unwrap().is_empty());
    let mut args = actor_scope.clone();
    args["action"] = json!({"kind":"edit","sourceCanonicalEmail":"fixture@example.invalid","displayName":"Renamed fixture","canonicalEmail":"renamed@example.invalid"});
    let preview = call("actors_preview_mutation", args).await.unwrap();
    assert_eq!(preview["status"], "ready", "{preview}");
    let mut args = actor_scope;
    args["review"] = preview["review"].clone();
    assert_eq!(
        call("actors_apply_mutation", args.clone()).await.unwrap()["status"],
        "applied"
    );
    assert_ne!(
        call("actors_apply_mutation", args).await.unwrap()["status"],
        "applied"
    );
    let actor_notice = until(&mut channels[1].1, |v| v["name"] == "actors:invalidated").await;
    assert_eq!(actor_notice["payload"]["projectPath"], json!(actual));
    assert_eq!(
        actor_notice["payload"]["repositoryId"],
        actors["repositoryId"]
    );
    while channels[2].1.try_recv().is_ok() {}
    let new = call("agent_actors_generate_id", json!({})).await.unwrap();
    let actor = json!({"id":new,"name":"Fixture actor","binding":{"participant":true}});
    let applied=call("agent_actors_mutate",json!({"projectPath":alias,"ownerPath":alias,"expectedVersion":null,"mutation":{"kind":"create","actor":actor}})).await.unwrap();
    assert_eq!(applied["status"], "applied", "{applied}");
    let definitions = call(
        "agent_actors_get",
        json!({"projectPath":alias,"spacePath":child,"standalone":false}),
    )
    .await
    .unwrap();
    assert_eq!(definitions["projectPath"], json!(alias));
    let actor = definitions["resolution"]["actors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["actor"]["id"] == new)
        .expect("inherited root actor");
    assert_eq!(actor["ownerPath"], json!(alias));
    assert!(
        definitions["ownerFingerprints"]
            .get(alias.to_str().unwrap())
            .is_some()
    );
    assert_eq!(
        read(
            "agent_actors_get",
            json!({"projectPath":actual,"spacePath":actual_child,"standalone":false})
        )
        .await
        .unwrap()["resolution"]["actors"][0]["ownerPath"],
        json!(actual)
    );
    assert!(
        wrong(
            "agent_actors_get",
            json!({"projectPath":other,"spacePath":other_child,"standalone":false})
        )
        .await
        .unwrap()["resolution"]["actors"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let signal = until(&mut channels[1].1, |v| {
        v["name"] == "agent-actors:invalidated"
    })
    .await;
    assert_eq!(signal["payload"]["projectPath"], json!(actual));
    assert!(
        tokio::time::timeout(Duration::from_millis(400), async {
            while let Some(event) = channels[2].1.recv().await {
                if event["name"] == "agent-actors:invalidated" {
                    return;
                }
            }
        })
        .await
        .is_err(),
        "other physical copy received actor invalidation"
    );
    // The link is a real unaffected portable Routine definition, not a
    // client-generated reference. No Routine execution is requested.
    let definition:svode_core::routines::model::RoutineDefinition=serde_json::from_value(json!({"name":"Actor reference","trigger":{"type":"manual"},"action":{"type":"run_agent","executor":format!("agent:{}",new.as_str().unwrap())},"body":"Fixture"})).unwrap();
    fs::create_dir_all(actual_child.join(".routines")).unwrap();
    fs::write(
        actual_child.join(".routines/reference.md"),
        svode_core::routines::parser::serialize_definition(
            &definition,
            "01arz3ndektsv4rrffq69g5fav",
        )
        .unwrap(),
    )
    .unwrap();
    let refs = call(
        "agent_actors_preview_delete_references",
        json!({"projectPath":alias,"ownerPath":alias,"actorId":new}),
    )
    .await
    .unwrap();
    assert_eq!(refs["projectPath"], json!(alias));
    assert_eq!(refs["references"][0]["ownerPath"], json!(child));
    assert_eq!(
        refs["references"][0]["routineId"],
        format!("{}:reference", actual_child.display())
    );
    let mode_id = call("agent_actors_generate_id", json!({})).await.unwrap();
    let mode_actor =
        json!({"id":mode_id,"name":"Mode actor","binding":{"agent":"codex","settings":[]}});
    let mutation=call("agent_actors_mutate",json!({"projectPath":alias,"ownerPath":alias,"expectedVersion":null,"mutation":{"kind":"create","actor":mode_actor}})).await.unwrap();
    assert_eq!(mutation["status"], "applied", "{mutation}");
    let before = fs::read(actual.join(".svode/agent-actors.json")).unwrap();
    let mode = json!({"agent":"codex","setting":"mode","value":"ask"});
    let update=call("agent_actors_mutate",json!({"projectPath":alias,"ownerPath":alias,"expectedVersion":mutation["version"],"mutation":{"kind":"set_mode","actorId":mode_id,"mode":mode}})).await.unwrap();
    assert_eq!(update["status"], "applied", "{update}");
    assert_eq!(
        fs::read(actual.join(".svode/agent-actors.json")).unwrap(),
        before
    );
    let actors = read(
        "agent_actors_get",
        json!({"projectPath":actual,"spacePath":actual,"standalone":false}),
    )
    .await
    .unwrap();
    assert_eq!(
        actors["resolution"]["actors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["actor"]["id"] == mode_id)
            .unwrap()["mode"],
        mode
    );
    for (task, _) in channels {
        task.abort();
    }
    routes.detach_window("first");
    routes.detach_window("reader");
    routes.detach_window("other");
    if process.try_wait().unwrap().is_none() {
        process.kill().await.unwrap();
    }
    let _ = process.wait().await;
}
