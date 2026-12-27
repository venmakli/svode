//! Native local and paired sources: a linked copy is not a window or a
//! second project owner, and passive catalogue reads never prepare it.
use super::*;
use crate::runtime::remote::{
    linked_sessions::{admit_navigation_fixture, fixture_lease},
    session_attachments::DeviceIntent,
};
use crate::ssh::catalog::{
    MachineCatalog,
    copies::{CopyContext, CopyMutation, SessionSnapshot},
};
use local::LocalHostIntent::JoinOnly;
use svode_agents::{custom::CustomAgentDefinition, host::AgentSetupHost};
use svode_core::{
    agent_adapters::AgentAdapterKind,
    runtime::identity::{DeviceIdentity, ParticipantProfile, RuntimeIdentity},
};
use svode_protocol::{ClientClass, ClientHello, SUPPORTED_GENERATIONS, stream::PositionedItem};
use svode_runtime::agent_sessions::CatalogOwner;

fn installation(root: &Path, binary: &Path, project: &Path, name: &str) -> InstalledProcess {
    let home = root.join(name);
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
    InstalledProcess {
        binary: binary.to_owned(),
        home,
        config,
        data,
        project: project.to_owned(),
    }
}

fn setup_agent(installation: &InstalledProcess, root: &Path, fake: &Path, name: &str) -> String {
    let release = root.join(name);
    fs::write(&release, []).unwrap();
    let setup = AgentSetupHost::new(&installation.data, installation.config.clone());
    for adapter in AgentAdapterKind::ALL {
        setup.set_choice(adapter.as_str(), false).unwrap();
    }
    setup
        .add_custom_agent(
            CustomAgentDefinition {
                name: "Fixture".into(),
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
        .to_owned()
}

async fn host(routes: &RemoteRoutes, process: &mut Child) -> local::LocalHostRoute {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(host) = routes.local_host(JoinOnly).await {
                return host;
            }
            assert!(process.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_linked_metadata_and_session_source_use_exact_native_local_and_paired_owners() {
    let Some(binary) = binary() else {
        return;
    };
    tokio::time::timeout(Duration::from_secs(100), exercise(binary))
        .await
        .expect("linked native fixture");
}

async fn exercise(binary: PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("sv-linked-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = dir.path().canonicalize().unwrap();
    let a = root.join("local-copy");
    let b = root.join("paired-copy");
    let anchor = root.join("other-open-project");
    let make = |path: &Path, name: &str| {
        scaffold::scaffold(
            path,
            "Same portable project",
            "",
            "",
            scaffold::Storage::Own,
        )
        .unwrap();
        scaffold::scaffold(
            &path.join("notes"),
            "Notes",
            "",
            "",
            scaffold::Storage::Inherited,
        )
        .unwrap();
        let child = scaffold::connect_child(path, "notes", "Notes", "", None)
            .unwrap()
            .id;
        fs::write(
            path.join("notes/Plan.md"),
            format!("---\ntitle: Plan\n---\n{name}\n"),
        )
        .unwrap();
        child
    };
    let child = make(&a, "Local physical copy");
    make(&b, "Paired physical copy");
    fs::copy(a.join(".svode/config.json"), b.join(".svode/config.json")).unwrap();
    // The fixture's Git identity matches its explicit paired profile. A
    // different author with unclassified work must still be refused by
    // the ordinary version-author admission.
    for path in [&a, &b] {
        svode_core::git::ops::ensure_svode_gitignore(path).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Synthetic owner"],
            vec!["config", "user.email", "linked@example.invalid"],
            vec!["config", "committer.name", "Svode"],
            vec!["config", "committer.email", "runtime@svode.invalid"],
            vec!["add", "."],
            vec!["commit", "-qm", "Fixture"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(path)
                    .args(args)
                    .env("HOME", &root)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
    scaffold::scaffold(&anchor, "Anchor", "", "", scaffold::Storage::Own).unwrap();
    let local = installation(&root, &binary, &anchor, "local-home");
    let remote = installation(&root, &binary, &b, "remote-home");
    for (installation, path, id) in [
        (&local, &a, "shared-id"),
        (&local, &anchor, "anchor"),
        (&remote, &b, "shared-id"),
    ] {
        registry::add(&installation.config, id, path.to_str().unwrap()).unwrap();
    }
    let fake = root.join("fake-acp");
    svode_testkit::write_executable(
        &fake,
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../crates/svode-server/tests/fixtures/attachment-agent.py"
        )),
    )
    .unwrap();
    let a_agent = setup_agent(&local, &root, &fake, "local-release");
    let b_agent = setup_agent(&remote, &root, &fake, "remote-release");
    // A conflicting historical embedded physical owner held before protected
    // startup blocks metadata writes until released and rescanned.
    ensure_server_profile(&local.config);
    let identity = Arc::new(RuntimeHost::open(&local.config).unwrap());
    let conflicting = LocalOwner::embedded(&identity).unwrap();
    let claim = conflicting.claim_project(&a).unwrap();
    let mut a_process = local.spawn();
    let mut b_process = remote.spawn();
    let routes = RemoteRoutes::client_only(local.config.clone());
    let remote_routes = RemoteRoutes::client_only(remote.config.clone());
    let a_host = host(&routes, &mut a_process).await;
    let b_host = host(&remote_routes, &mut b_process).await;
    let (machine, caller) = RuntimeIdentity::read_local(&local.config).unwrap();
    let (remote_machine, _) = RuntimeIdentity::read_local(&remote.config).unwrap();
    assert_ne!(machine.id, remote_machine.id);
    let records = routes
        .registered_copy_records(machine.id, caller)
        .await
        .unwrap();
    let record = records
        .iter()
        .find(|r| r.address.project_id == "shared-id")
        .unwrap()
        .clone();
    let b_address = b_host.address("shared-id".into());
    let status_before = a_host.registered_snapshot(&record.address).await.unwrap();
    let service_before = fs::read(local.config.join("service.json")).ok();
    let context = CopyContext::Client {
        machine: machine.clone(),
        caller,
        registered: Some(records),
    };
    let catalog = Arc::new(MachineCatalog::new(&local.config));
    catalog
        .save_machine(remote_machine.clone(), "isolated fixture".into())
        .unwrap();
    let group = catalog
        .save_linked_project(
            &context,
            record.address.clone(),
            b_address.clone(),
            b_host.registered_snapshot(&b_address).await.unwrap(),
            || Ok(()),
        )
        .unwrap()
        .groups
        .remove(0);
    assert!(routes.window("window").is_none());
    // While the competing embedded claim is held, protected startup refuses
    // both operational and metadata admission without mutating files.
    assert!(matches!(
        routes.linked_local_route(&record, false, false).await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        routes.linked_local_route(&record, true, false).await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(!a.join(".svode/navigation.json").exists());
    drop(claim);
    drop(conflicting);
    drop(identity);
    a_host.recheck_projects().await.unwrap();
    assert!(matches!(
        routes.linked_local_route(&record, false, false).await,
        Err(RuntimeError::RemoteConnectionUnavailable)
    ));
    let metadata = routes
        .linked_local_route(&record, true, false)
        .await
        .unwrap();
    let saved = call(
        &metadata,
        "agent_sessions_list_saved",
        json!({"projectPath":a}),
    )
    .await;
    assert_eq!(saved["owner"]["machineId"], json!(machine.id));
    // Home Search may list children without hydrating operational stores.
    assert_eq!(
        call(&metadata, "list_spaces", json!({"spacePath":a})).await[0]["id"],
        child
    );
    assert!(
        metadata
            .call(
                "read_page",
                json!({"space":a.join("notes"),"path":"Plan.md"}),
                None
            )
            .await
            .is_err()
    );
    let pin = json!({"projectPath":a,"item":{"key":{"kind":"page","spaceId":child,"path":"Plan.md"},"title":"Local plan"}});
    assert_eq!(
        call(&metadata, "navigation_pin", pin).await["pinned"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    metadata.close();
    assert!(a.join(".svode/navigation.json").is_file());
    assert!(!b.join(".svode/navigation.json").exists());
    assert_eq!(
        a_host
            .registered_snapshot(&record.address)
            .await
            .unwrap()
            .last_opened,
        status_before.last_opened
    );
    assert_eq!(
        fs::read(local.config.join("service.json")).ok(),
        service_before
    );
    assert!(
        matches!(
            routes.linked_local_route(&record, false, false).await,
            Err(RuntimeError::RemoteConnectionUnavailable)
        ),
        "peek did not open or watch a project"
    );

    let device = DeviceIdentity {
        id: caller.device_id,
        name: machine.name.clone(),
    };
    let connector: copy::CopyConnector = Arc::new({
        let config = remote.config.clone();
        let device = device.clone();
        let expected = remote_machine.id;
        move || {
            let config = config.clone();
            let device = device.clone();
            Box::pin(async move {
                let io = svode_runtime::local::connect(&config)
                    .await
                    .map_err(|_| RuntimeError::RemoteConnectionUnavailable)?;
                let channel = ChannelClient::connect_owner(
                    io,
                    ClientHello {
                        generations: SUPPORTED_GENERATIONS,
                        client_class: ClientClass::Desktop,
                        build: "linked fixture".into(),
                    },
                    device,
                    Some(expected),
                )
                .await
                .map_err(status::channel_failure)?;
                channel
                    .confirm_owner_profile(&ParticipantProfile {
                        name: "Synthetic owner".into(),
                        email: "linked@example.invalid".into(),
                    })
                    .await
                    .map_err(status::channel_failure)?;
                Ok(channel)
            })
        }
    });
    let paired = routes
        .joined_session_copy(b_address.clone(), connector.clone())
        .unwrap();
    paired.config().await.unwrap();
    routes.bind("window", paired.clone());
    let b_key = paired.root_key();
    let paired_client = paired.connect().await.unwrap();
    assert!(
        !paired_client
            .hello()
            .capabilities
            .contains(&Capability::NavigationExpansion)
    );
    assert!(
        paired
            .call(
                "navigation_save_expanded_paths",
                json!({"space":b_key,"paths":["Folder"]}),
                None
            )
            .await
            .is_err()
    );
    let query = json!({"projectPath":b_key,"space":b_key,"collectionPath":"","viewName":"Cards"});
    assert_eq!(
        call(&paired, "personal_view_read", query).await["owner"],
        "participant"
    );

    // Explicit source retry admits only the exact local registration and no
    // window-open stamp/service approval. Its native path remains local.
    let linked = routes
        .linked_local_route(&record, false, true)
        .await
        .unwrap();
    assert!(routes.current("window", &paired));
    assert_eq!(
        a_host
            .registered_snapshot(&record.address)
            .await
            .unwrap()
            .last_opened,
        status_before.last_opened
    );
    assert_eq!(
        fs::read(local.config.join("service.json")).ok(),
        service_before
    );
    let root_path = linked.root_key();
    let space = a.join("notes");
    call(
        &linked,
        "navigation_save_expanded_paths",
        json!({"space":space,"paths":["Notes/Folder"]}),
    )
    .await;
    assert_eq!(
        call(&linked, "navigation_expanded_paths", json!({"space":space})).await,
        json!(["Notes/Folder"])
    );
    assert_eq!(
        call(
            &linked,
            "navigation_expanded_paths",
            json!({"space":root_path})
        )
        .await,
        json!([])
    );
    assert_eq!(
        svode_runtime::navigation::state::expanded_paths(&space).unwrap(),
        vec!["Notes/Folder"]
    );
    assert!(
        linked
            .call(
                "navigation_save_expanded_paths",
                json!({"space":b.join("notes"),"paths":["wrong"]}),
                None
            )
            .await
            .is_err()
    );
    assert!(!b.join(".svode/navigation.json").exists());
    let paired_child = space_key(&b_address, &child);
    // The normal collection projection stays with each physical artifact
    // route, even while a session lease targets the other copy.
    for (route, project, owner_space, title) in [
        (
            &linked,
            root_path.as_str(),
            space.to_str().unwrap(),
            "Local item",
        ),
        (
            &paired,
            b_key.as_str(),
            paired_child.as_str(),
            "Paired item",
        ),
    ] {
        let collection = call(
            route,
            "create_collection",
            json!({"projectPath":project,"space":owner_space,"parentPath":null,"title":"Tasks"}),
        )
        .await;
        let path = collection["path"]
            .as_str()
            .unwrap()
            .strip_suffix("/README.md")
            .unwrap();
        let item = call(
            route,
            "create_page",
            json!({"projectPath":project,"space":owner_space,"parentPath":path,"title":title}),
        )
        .await;
        let rows = call(
            route,
            "query_collection_items",
            json!({"projectPath":project,"space":owner_space,"collectionPath":path}),
        )
        .await;
        assert!(
            rows.as_array()
                .unwrap()
                .iter()
                .any(|row| row["path"] == item["path"])
        );
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert!(rows.to_string().contains(title));
    }

    let lookup =
        json!({"projectPath":root_path,"space":space,"collectionPath":"","viewName":"Cards"});
    assert_eq!(
        call(&linked, "personal_view_read", lookup.clone()).await,
        json!({"owner":"client"})
    );
    let mut wrong = lookup.clone();
    wrong["space"] = json!(b.join("notes"));
    assert!(
        linked
            .call("personal_view_read", wrong, None)
            .await
            .is_err()
    );
    let mut write = lookup;
    write["state"] = json!(null);
    assert!(
        linked
            .call("personal_view_write", write, None)
            .await
            .is_err()
    );

    // Both physical copies have identical portable IDs. The linked lease
    // binds owner, artifact window, membership token and exact channel.
    let a_owner = linked.agent_owner(&linked.connect().await.unwrap());
    let b_owner = paired.agent_owner(&paired_client);
    let lease = fixture_lease(
        context.clone(),
        &group,
        paired.clone(),
        linked.clone(),
        a_owner,
    );
    let source = lease
        .fixture_source(
            &catalog,
            &routes,
            Some(&b_key),
            42,
            &root_path,
            Some(a_owner.participant_id),
        )
        .unwrap();
    assert!(Arc::ptr_eq(&source, &linked));
    assert!(
        lease
            .fixture_source(
                &catalog,
                &routes,
                Some(&b_key),
                42,
                &root_path,
                Some(b_owner.participant_id)
            )
            .is_err()
    );
    assert!(
        lease
            .fixture_source(
                &catalog,
                &routes,
                Some(&b_key),
                42,
                &b_key,
                Some(b_owner.participant_id)
            )
            .is_err()
    );
    assert!(
        lease
            .fixture_source(
                &catalog,
                &routes,
                Some(&b_key),
                43,
                &root_path,
                Some(a_owner.participant_id)
            )
            .is_err()
    );
    let file = root.join("device.pdf");
    let bytes = b"%PDF exact linked custody";
    fs::write(&file, bytes).unwrap();
    let intent = |agent: &str, cwd: &str| {
        serde_json::from_value::<DeviceIntent>(json!({"target":{"kind":"new","agent":agent,"cwd":cwd},"parts":[{"type":"text","text":"Read"},{"type":"device","path":file,"name":"Linked.pdf"}],"settings":[],"hold":null,"mark":null})).unwrap()
    };
    let attempt = uuid::Uuid::new_v4();
    let sent = source
        .send_chat_attachments(
            attempt,
            intent(&a_agent, space.to_str().unwrap()),
            None,
            &|| false,
        )
        .await
        .unwrap();
    assert_eq!(sent["status"], "accepted", "{sent:?}");
    assert_eq!(source.check_chat_send(attempt).await.unwrap(), sent);
    let paired_attempt = uuid::Uuid::new_v4();
    let other = paired
        .send_chat_attachments(
            paired_attempt,
            intent(&b_agent, &paired_child),
            None,
            &|| false,
        )
        .await
        .unwrap();
    assert_eq!(other["status"], "accepted", "{other:?}");
    // Acceptance and journal completion are separate. Do not race history.
    tokio::time::timeout(Duration::from_secs(12), async {
        while !root.join("local-release.prompts.jsonl").is_file()
            || !root.join("remote-release.prompts.jsonl").is_file()
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    let session: SessionKey = decode(sent["session"].clone()).unwrap();
    let channel = source.connect().await.unwrap();
    let mut activity = channel
        .follow(
            source.project_target(),
            Capability::AgentSessions,
            svode_runtime::agent_sessions::ActivityTarget {
                session: session.clone(),
                assignment: None,
            }
            .object(),
            None,
        )
        .await
        .unwrap();
    let Some(PositionedItem::Snapshot { value, .. }) = activity.next().await.unwrap() else {
        panic!("session history")
    };
    let reference = value["items"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["segments"].as_array().into_iter().flatten())
        .filter_map(|segment| segment["uri"].as_str())
        .find(|uri| uri.starts_with("svode-session-attachment:"))
        .expect("custody reference");
    // c.3 physical native-open proof is issued by the same exact session
    // source as its bytes. The test inspects the authorized proof and does
    // not invoke an OS viewer; the window/lease fence must still be current.
    use svode_runtime::content_source::{native::NativeSource, session::SessionSourceReference};
    let observed = |participant| NativeSource::SessionFile {
        session: session.clone(),
        reference: SessionSourceReference::Custody {
            reference: reference.to_owned(),
        },
        expected_participant: participant,
    };
    let native = source
        .native_observed_path(observed(a_owner.participant_id), |proof| {
            lease.fixture_source(
                &catalog,
                &routes,
                Some(&b_key),
                42,
                &root_path,
                Some(a_owner.participant_id),
            )?;
            let path = proof.require_current()?;
            assert!(path.starts_with(&local.config));
            assert_ne!(path, file.as_path());
            Ok(fs::read(path).unwrap())
        })
        .await
        .unwrap();
    assert_eq!(native, bytes);
    assert!(
        source
            .native_observed_path::<()>(observed(b_owner.participant_id), |_| panic!(
                "foreign participant native effect"
            ))
            .await
            .is_err()
    );
    assert!(
        paired
            .native_observed_path::<()>(observed(a_owner.participant_id), |_| panic!(
                "paired native effect"
            ))
            .await
            .is_err()
    );
    let anchor_record = context
        .local_record(&a_host.address("anchor".into()))
        .unwrap();
    let other_local = routes
        .linked_local_route(&anchor_record, false, false)
        .await
        .unwrap();
    assert!(
        other_local
            .native_observed_path::<()>(observed(a_owner.participant_id), |_| panic!(
                "wrong project native effect"
            ))
            .await
            .is_err()
    );
    other_local.close();
    let issue = json!({"projectPath":root_path,"session":sent["session"],"expectedParticipant":a_owner.participant_id,"reference":{"kind":"custody","reference":reference}});
    let descriptor = call(&source, "content_source_session_issue", issue.clone()).await;
    let token = descriptor["capabilityToken"].as_str().unwrap();
    assert_eq!(
        source
            .read_session_content(token, false, None)
            .await
            .unwrap()
            .2,
        bytes
    );
    assert!(
        paired
            .read_session_content(token, false, None)
            .await
            .is_err()
    );
    let mut wrong = issue;
    wrong["projectPath"] = json!(b_key);
    assert!(
        paired
            .call("content_source_session_issue", wrong, None)
            .await
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(b.join("notes/Plan.md")).unwrap(),
        "---\ntitle: Plan\n---\nPaired physical copy\n"
    );

    let remote_list = call(
        &paired,
        "agent_sessions_refresh",
        json!({"projectPath":b_key}),
    )
    .await;
    let remote_owner: CatalogOwner = decode(remote_list["owner"].clone()).unwrap();
    catalog
        .save_session_snapshot(
            &context,
            group.id,
            &record.address,
            SessionSnapshot {
                address: b_address.clone(),
                owner: remote_owner,
                result: remote_list.clone(),
            },
            group.admission(&record.address),
            group.admission(&b_address),
        )
        .unwrap();
    let nav = json!({"projectPath":root_path,"item":{"key":{"kind":"session","sessionId":remote_list["sessions"][0]["id"]},"title":"Paired session"}});
    let admission = admit_navigation_fixture(
        catalog.clone(),
        context.clone(),
        record.address.clone(),
        "navigation_pin",
        &nav,
    )
    .unwrap();
    assert!(
        source
            .call_navigation("navigation_pin", nav.clone(), &admission)
            .await
            .unwrap()["pinned"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["key"] == nav["item"]["key"])
    );
    let offline = CopyContext::Client {
        machine: machine.clone(),
        caller,
        registered: None,
    };
    assert_eq!(
        catalog.project_copies(&offline).unwrap().groups[0].id,
        group.id
    );
    assert!(
        catalog
            .session_snapshot(
                &offline,
                group.id,
                &record.address,
                &b_address,
                group.admission(&record.address),
                group.admission(&b_address)
            )
            .unwrap()
            .is_some()
    );
    catalog
        .mutate_copies(
            &offline,
            record.address.clone(),
            CopyMutation::Unlink {
                copy: b_address.clone(),
            },
        )
        .unwrap();
    assert!(
        lease
            .fixture_source(
                &catalog,
                &routes,
                Some(&b_key),
                42,
                &root_path,
                Some(a_owner.participant_id)
            )
            .is_err()
    );
    assert!(
        source
            .call_navigation("navigation_pin", nav, &admission)
            .await
            .is_err()
    );
    assert!(
        source
            .native_observed_path::<()>(observed(a_owner.participant_id), |proof| {
                lease.fixture_source(
                    &catalog,
                    &routes,
                    Some(&b_key),
                    42,
                    &root_path,
                    Some(a_owner.participant_id),
                )?;
                let _ = proof.require_current()?;
                panic!("unlinked native effect")
            })
            .await
            .is_err()
    );
    let (_, snapshot_address) = catalog.saved_project(&b_key).unwrap();
    assert_eq!(snapshot_address, b_address, "unlink preserves saved copy");
    let group2 = catalog
        .save_linked_project(
            &context,
            record.address.clone(),
            b_address.clone(),
            b_host.registered_snapshot(&b_address).await.unwrap(),
            || Ok(()),
        )
        .unwrap()
        .groups
        .remove(0);
    assert_ne!(group2.admission(&b_address), group.admission(&b_address));
    assert!(
        lease
            .fixture_source(
                &catalog,
                &routes,
                Some(&b_key),
                42,
                &root_path,
                Some(a_owner.participant_id)
            )
            .is_err()
    );
    let renewed = fixture_lease(
        context.clone(),
        &group2,
        paired.clone(),
        source.clone(),
        a_owner,
    );
    assert!(
        renewed
            .fixture_source(
                &catalog,
                &routes,
                Some(&b_key),
                42,
                &root_path,
                Some(a_owner.participant_id)
            )
            .is_ok()
    );
    let retarget = routes
        .linked_local_route(&record, false, false)
        .await
        .unwrap();
    routes.bind("window", retarget);
    assert!(
        renewed
            .fixture_source(
                &catalog,
                &routes,
                Some(&root_path),
                42,
                &root_path,
                Some(a_owner.participant_id)
            )
            .is_err()
    );
    let returned = routes
        .joined_session_copy(b_address.clone(), connector)
        .unwrap();
    returned.config().await.unwrap();
    routes.bind("window", returned.clone());
    assert!(
        renewed
            .fixture_source(
                &catalog,
                &routes,
                Some(&b_key),
                42,
                &root_path,
                Some(a_owner.participant_id)
            )
            .is_err(),
        "A→B→A even same address rejects late source"
    );
    drop(activity);
    let active = returned.connect().await.unwrap();
    source.connect().await.unwrap().disconnect();
    source.close();
    assert!(Arc::ptr_eq(&active, &returned.connect().await.unwrap()));
    assert!(!active.is_closed());
    paired.close();
    returned.close();
    a_process.kill().await.unwrap();
    b_process.kill().await.unwrap();
    assert!(
        routes
            .linked_local_route(&record, true, false)
            .await
            .is_err(),
        "stopped host not restarted"
    );
}
