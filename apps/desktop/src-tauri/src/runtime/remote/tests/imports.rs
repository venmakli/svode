//! Prepared local import/attachment parity against the actual server. The
//! provider is a deterministic fixture; all project and custody bytes are real.
use super::*;
use crate::attachments::managed_import::admit_import_route;
use crate::runtime::remote::session_attachments::DeviceIntent;
use local::LocalHostIntent::JoinOnly;
use svode_agents::{custom::CustomAgentDefinition, host::AgentSetupHost};
use svode_core::agent_adapters::AgentAdapterKind;
use svode_protocol::{OperationKey, stream::PositionedItem};
use svode_runtime::attachment_import::DeviceImportSource;

fn git(home: &Path, project: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(project)
        .args(args)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

async fn prompts(journal: &Path, count: usize) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if let Ok(text) = fs::read_to_string(journal)
                && text.ends_with('\n')
                && text.lines().count() >= count
            {
                return text
                    .lines()
                    .map(|row| serde_json::from_str(row).unwrap())
                    .collect();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("complete synthetic ACP prompt records")
}

fn links(row: &Value) -> Vec<PathBuf> {
    row.as_array()
        .unwrap()
        .iter()
        .filter(|part| part["type"] == "resource_link")
        .map(|part| {
            url::Url::parse(part["uri"].as_str().unwrap())
                .unwrap()
                .to_file_path()
                .unwrap()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_managed_import_cover_and_chat_attachments_keep_exact_owner() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(100), exercise(binary))
        .await
        .expect("prepared local attachment fixture");
}

async fn exercise(binary: PathBuf) {
    let fixture = tempfile::Builder::new()
        .prefix("sv-import-")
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
        let config_path = project.join(".svode/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["assets"] = json!({"strategy":"in-git"});
        fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        fs::write(
            child.join("Plan.md"),
            format!("---\ntitle: Plan\n---\n{text}\n"),
        )
        .unwrap();
        fs::write(
            child.join("Other.md"),
            "---\ntitle: Other\n---\nUntouched\n",
        )
        .unwrap();
        git(&home, project, &["init", "-q"]);
        git(
            &home,
            project,
            &["config", "user.name", "Attachment fixture"],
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
    let space_id = make(&actual, "First source");
    let _ = make(&other, "Second source");
    fs::copy(
        actual.join(".svode/config.json"),
        other.join(".svode/config.json"),
    )
    .unwrap();
    symlink(&actual, &alias).unwrap();
    registry::add(&config, "first", alias.to_str().unwrap()).unwrap();
    registry::add(&config, "other", other.to_str().unwrap()).unwrap();
    let other_before = fs::read(other.join("notes/Plan.md")).unwrap();

    let release = root.join("release");
    fs::write(&release, []).unwrap();
    let journal = release.with_extension("prompts.jsonl");
    let fake = root.join("fixture-acp");
    svode_testkit::write_executable(
        &fake,
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../crates/svode-server/tests/fixtures/attachment-agent.py"
        )),
    )
    .unwrap();
    let setup = AgentSetupHost::new(&data, config.clone());
    for adapter in AgentAdapterKind::ALL {
        setup.set_choice(adapter.as_str(), false).unwrap();
    }
    let agent = setup
        .add_custom_agent(
            CustomAgentDefinition {
                name: "Attachment fixture".into(),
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
        .as_str()
        .to_owned();
    drop(setup);

    let mut server = InstalledProcess {
        binary,
        home: home.clone(),
        config: config.clone(),
        data,
        project: actual.clone(),
    }
    .spawn();
    let routes = RemoteRoutes::client_only(config.clone());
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
    let route = routes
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
    let project = alias.to_str().unwrap();
    let other_project = other.to_str().unwrap();
    assert!(Arc::ptr_eq(
        &route,
        &admit_import_route(&routes, "first", project, None).unwrap()
    ));
    assert!(matches!(
        admit_import_route(&routes, "first", other_project, None),
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        admit_import_route(&routes, "first", project, Some(123)),
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        admit_import_route(&routes, "closed", project, None),
        Err(RuntimeError::RuntimeUnavailable)
    ));

    // Native picker/virtual paste share exactly the same byte reader and host
    // destination admission. No legacy asset pool or client project write.
    let source_path = root.join("guide.pdf");
    let pdf = b"%PDF synthetic device bytes";
    fs::write(&source_path, pdf).unwrap();
    let source = || DeviceImportSource::open(source_path.to_str().unwrap()).unwrap();
    let cancelled = route
        .import_attachment(
            Some(space_id.clone()),
            "Other.md".into(),
            None,
            source(),
            uuid::Uuid::new_v4(),
            &|| true,
        )
        .await;
    assert!(
        matches!(cancelled, Err(RuntimeError::Operation { code, .. }) if code == "attachment_import_cancelled")
    );
    assert!(actual.join("notes/Other.md").is_file());
    assert!(!actual.join("notes/Other").exists());
    assert!(
        route
            .import_attachment(
                Some("not-an-issued-space".into()),
                "Plan.md".into(),
                None,
                source(),
                uuid::Uuid::new_v4(),
                &|| false
            )
            .await
            .is_err()
    );
    let operation = uuid::Uuid::new_v4();
    let imported = route
        .import_attachment(
            Some(space_id.clone()),
            "Plan.md".into(),
            None,
            source(),
            operation,
            &|| false,
        )
        .await
        .unwrap();
    assert_eq!(imported["contentPath"], "Plan/README.md");
    assert_eq!(imported["attachmentPath"], "Plan/guide.pdf");
    assert_eq!(imported["markdownUrl"], "guide.pdf");
    assert_eq!(imported["sizeBytes"], pdf.len());
    assert_eq!(fs::read(actual.join("notes/Plan/guide.pdf")).unwrap(), pdf);
    assert!(
        fs::read_to_string(actual.join("notes/Plan/README.md"))
            .unwrap()
            .contains("First source")
    );
    assert_eq!(fs::read(other.join("notes/Plan.md")).unwrap(), other_before);
    assert!(!other.join("notes/Plan").exists());

    // A virtual/pasted image is first materialized only in private device
    // storage, then published by the same import. Cover metadata is a
    // separate canonical Page write, not part of the import's result.
    let png = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\x0d\x49\x44\x41\x54\x78\x9c\x63\xf8\xcf\xc0\xf0\x1f\x00\x05\x00\x01\xff\x89\x99\x3d\x1d\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";
    let virtual_dir = root.join("virtual");
    fs::create_dir_all(&virtual_dir).unwrap();
    let cover_source =
        crate::native_file_drop::materialize_drop_bytes(&virtual_dir, "cover.png", png).unwrap();
    let cover = route
        .import_attachment(
            Some(space_id.clone()),
            "Plan/README.md".into(),
            None,
            DeviceImportSource::open(cover_source.to_str().unwrap()).unwrap(),
            uuid::Uuid::new_v4(),
            &|| false,
        )
        .await
        .unwrap();
    assert_eq!(cover["coverPath"], "Plan/cover.png");
    assert_eq!(fs::read(actual.join("notes/Plan/cover.png")).unwrap(), png);
    assert!(
        !fs::read_to_string(actual.join("notes/Plan/README.md"))
            .unwrap()
            .contains("cover:")
    );
    let metadata = json!({"type":"image","path":cover["coverPath"],"position":50});
    let child = alias.join("notes");
    let updated = route.call("update_page_field", json!({"space":child,"projectPath":alias,"filePath":cover["contentPath"],"field":"cover","value":metadata}), None).await.unwrap();
    assert_eq!(updated["meta"]["cover"], metadata);
    assert!(!actual.join(".assets").exists());
    let client = route.connect().await.unwrap();
    let key = OperationKey {
        instance_id: client.hello().instance_id,
        key: operation,
    };
    assert_eq!(
        route
            .check_attachment_import(Some(key), None)
            .await
            .unwrap(),
        imported
    );
    assert_eq!(
        route
            .check_attachment_import(None, Some(operation))
            .await
            .unwrap(),
        imported
    );
    routes.detach_window("first");
    assert!(matches!(
        svode_client::attachments::readback(
            routes.window("first"),
            project,
            false,
            svode_client::attachments::attempts::Kind::Chat
        ),
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    assert_eq!(
        routes
            .check_detached_local_import(project, Some(key), None)
            .await
            .unwrap(),
        imported
    );
    assert!(matches!(
        routes
            .check_detached_local_import(other_project, Some(key), None)
            .await,
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    assert!(matches!(
        admit_import_route(&routes, "first", project, None),
        Err(RuntimeError::RuntimeUnavailable)
    ));
    assert_eq!(
        fs::read_dir(actual.join("notes/Plan"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pdf"))
            .count(),
        1
    );

    // A same-machine local picker/paste/drop keeps links (including folders
    // outside the project), never creates project files or a custody copy.
    let folder = root.join("device-folder");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("child.txt"), b"not recursively uploaded").unwrap();
    let child = actual.join("notes");
    let refused = reader.call("agent_runtime_start_session",json!({
        "agent":agent,"cwd":child,"projectPath":actual,"settings":[],"hold":null,"mark":null,
        "prompt":[{"type":"file","path":root.join("missing.txt"),"name":"Missing"}]
    }),None).await;
    assert!(refused.is_err());
    assert!(
        !journal.exists(),
        "missing local link never reached provider"
    );
    let plain = reader.call("agent_runtime_start_session",json!({
        "agent":agent,"cwd":child,"projectPath":actual,"settings":[],"hold":null,"mark":null,
        "prompt":[{"type":"text","text":"Read exact links"},{"type":"file","path":source_path,"name":"Guide.pdf"},{"type":"file","path":cover_source,"name":"Pasted.png"},{"type":"file","path":format!("{}/",folder.display()),"name":"Folder"}]
    }),None).await.unwrap();
    assert_eq!(plain["outcome"], "started", "{plain:?}");
    let plain_links = links(&prompts(&journal, 1).await[0]);
    assert_eq!(plain_links.len(), 3);
    assert_eq!(plain_links[0], source_path);
    assert_eq!(plain_links[1], cover_source);
    assert_eq!(plain_links[2], folder);
    assert_eq!(
        fs::read(folder.join("child.txt")).unwrap(),
        b"not recursively uploaded"
    );
    assert!(!config.join("session-attachments").exists());

    // The raw owner-device projection does NOT acquire the OS-local
    // absolute-link exception. Its portable source authorization is unchanged.
    let device = svode_core::runtime::identity::DeviceIdentity {
        id: uuid::Uuid::new_v4(),
        name: "Paired fixture".into(),
    };
    let paired = ChannelClient::connect_owner(
        svode_runtime::local::connect(&config).await.unwrap(),
        svode_protocol::ClientHello {
            generations: svode_protocol::SUPPORTED_GENERATIONS,
            client_class: svode_protocol::ClientClass::Desktop,
            build: "paired fixture".into(),
        },
        device,
        Some(reader.address.machine_id),
    )
    .await
    .unwrap();
    paired
        .confirm_owner_profile(&svode_core::runtime::identity::ParticipantProfile {
            name: "Paired fixture".into(),
            email: "paired@example.invalid".into(),
        })
        .await
        .unwrap();
    // Prove the refusal comes from path authorization, not an unconfirmed
    // remote profile or a missing capability.
    assert!(matches!(paired.call_keyed(
        RequestAddress::Space { project:reader.address.clone(),space_id:Some(space_id.clone()) },
        "agent_runtime_start_session", json!({"agent":agent,"settings":[],"hold":null,"mark":null,"prompt":[{"type":"file","path":source_path,"name":"Other authority"}]}).as_object().unwrap().clone(),
        paired.operation_key(),
    ).await, Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "path_not_accessible"));

    // Wait for the prior linked prompt to settle before submitting one
    // explicitly device-staged source through the existing custody owner.
    let client = reader.connect().await.unwrap();
    let session: SessionKey = serde_json::from_value(plain["session"].clone()).unwrap();
    let activity_target = svode_runtime::agent_sessions::ActivityTarget {
        session: session.clone(),
        assignment: None,
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut activity = client
                .follow(
                    reader.project_target(),
                    Capability::AgentSessions,
                    activity_target.object(),
                    None,
                )
                .await
                .unwrap();
            if let Some(PositionedItem::Snapshot { value, .. }) = activity.next().await.unwrap()
                && value["turn"]["phase"] == "none"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let intent = || {
        serde_json::from_value::<DeviceIntent>(json!({
        "target":{"kind":"existing","session":session},"parts":[{"type":"text","text":"Device custody"},{"type":"device","path":source_path,"name":"Device.pdf"},{"type":"host","path":format!("{}/",folder.display()),"name":"Folder"}],
        "settings":[],"hold":null,"mark":null,
    })).unwrap()
    };
    assert_eq!(
        reader
            .send_chat_attachments(uuid::Uuid::new_v4(), intent(), None, &|| true)
            .await
            .unwrap()["status"],
        "not_sent"
    );
    let recursive = serde_json::from_value::<DeviceIntent>(json!({
        "target":{"kind":"existing","session":session},"parts":[{"type":"device","path":folder,"name":"Folder"}],
        "settings":[],"hold":null,"mark":null,
    })).unwrap();
    assert_eq!(
        reader
            .send_chat_attachments(uuid::Uuid::new_v4(), recursive, None, &|| false)
            .await
            .unwrap()["status"],
        "not_sent"
    );
    assert_eq!(prompts(&journal, 1).await.len(), 1);
    let attempt = uuid::Uuid::new_v4();
    let staged = reader
        .send_chat_attachments(attempt, intent(), None, &|| false)
        .await
        .unwrap();
    assert_eq!(staged["status"], "accepted", "{staged:?}");
    assert_eq!(staged["session"], plain["session"]);
    let sent = prompts(&journal, 2).await;
    assert_eq!(sent.len(), 2);
    let staged_links = links(&sent[1]);
    assert_eq!(staged_links.len(), 2);
    assert!(staged_links[0].starts_with(&config));
    assert_ne!(staged_links[0], source_path);
    assert_eq!(fs::read(&staged_links[0]).unwrap(), pdf);
    assert_eq!(staged_links[1], folder);
    assert_eq!(reader.check_chat_send(attempt).await.unwrap(), staged);
    assert!(second.check_chat_send(attempt).await.is_err());
    // Custody history has its own durable, exact session/project reference.
    let mut activity = client
        .follow(
            reader.project_target(),
            Capability::AgentSessions,
            activity_target.object(),
            None,
        )
        .await
        .unwrap();
    let Some(PositionedItem::Snapshot { value, .. }) = activity.next().await.unwrap() else {
        panic!("activity snapshot")
    };
    let reference = value["items"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["segments"].as_array().into_iter().flatten())
        .filter_map(|segment| segment["uri"].as_str())
        .find(|uri| uri.starts_with("svode-session-attachment:"))
        .expect("retained source in session history");
    let descriptor = |reference: &str| {
        json!({"session":session,"reference":reference})
            .as_object()
            .unwrap()
            .clone()
    };
    assert_eq!(
        client
            .call(
                reader.project_target(),
                "session_attachments_describe",
                descriptor(reference)
            )
            .await
            .unwrap()["sizeBytes"],
        pdf.len()
    );
    assert!(
        client
            .call(
                second.project_target(),
                "session_attachments_describe",
                descriptor(reference)
            )
            .await
            .is_err()
    );
    assert_eq!(
        prompts(&journal, 2).await.len(),
        2,
        "checks never replay a prompt"
    );
    assert_eq!(fs::read(other.join("notes/Plan.md")).unwrap(), other_before);
    assert!(!actual.join("session-attachments").exists());
    assert!(!other.join("session-attachments").exists());
    drop(activity);
    routes.detach_window("reader");
    routes.detach_window("other");
    server.kill().await.unwrap();
    assert!(matches!(
        routes
            .check_detached_local_import(project, Some(key), None)
            .await,
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
}
