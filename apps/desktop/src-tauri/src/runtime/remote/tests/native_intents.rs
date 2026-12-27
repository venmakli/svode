//! Actual same-machine server/source, with observable device handoffs rather
//! than opening installed programs or touching the user's Home.
use super::*;
use local::LocalHostIntent::JoinOnly;
use svode_core::git::conflict_file::{FileResolution, PlaceChoice, Side};
use svode_runtime::content_source::{
    ContentSourceState,
    native::{NativePathProof, NativeSource},
};
use svode_runtime::git::config_repair::{CONFIG_PATH, ConfigRepairAction};

fn git(home: &Path, root: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

fn ok(home: &Path, root: &Path, args: &[&str]) -> String {
    let output = git(home, root, args);
    assert!(output.status.success(), "{args:?}: {:?}", output);
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_native_intents_and_degraded_repair_exact_source() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(100), exercise(binary))
        .await
        .unwrap();
}

async fn exercise(binary: PathBuf) {
    let fixture = tempfile::Builder::new()
        .prefix("sv-open-")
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
    let first = root.join("first");
    let alias = root.join("selected");
    let other = root.join("other");
    let broken = root.join("broken");
    let deleted = root.join("deleted");
    let make = |project: &Path, tag: &str| {
        scaffold::scaffold(project, "Same project", "", "", scaffold::Storage::Own).unwrap();
        let notes = project.join("notes");
        scaffold::scaffold(&notes, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
        let id = scaffold::connect_child(project, "notes", "Notes", "", None)
            .unwrap()
            .id;
        fs::write(notes.join("guide.pdf"), format!("%PDF-{tag}")).unwrap();
        // The external Media intent preserves local open even if bytes
        // are not decodable by the preview renderer.
        fs::write(notes.join("picture.png"), format!("image {tag}")).unwrap();
        fs::write(notes.join("manual.md"), "fixture").unwrap();
        let skill = notes.join(".agents/skills/demo");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: demo\ndescription: fixture\n---\nSkill\n",
        )
        .unwrap();
        fs::write(skill.join("guide.pdf"), format!("%PDF-skill {tag}")).unwrap();
        fs::write(project.join("sibling.md"), "base\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Native Fixture"],
            vec!["config", "user.email", "native@example.invalid"],
            vec!["config", "commit.gpgsign", "false"],
            vec!["add", "."],
            vec!["commit", "-qm", "Fixture"],
        ] {
            ok(&home, project, &args);
        }
        id
    };
    let child_id = make(&first, "first");
    make(&other, "other");
    make(&broken, "broken");
    make(&deleted, "deleted");
    fs::copy(first.join(CONFIG_PATH), other.join(CONFIG_PATH)).unwrap();
    symlink(&first, &alias).unwrap();
    registry::add(&config, "first", alias.to_str().unwrap()).unwrap();
    registry::add(&config, "other", other.to_str().unwrap()).unwrap();
    registry::add(&config, "broken", broken.to_str().unwrap()).unwrap();
    registry::add(&config, "deleted", deleted.to_str().unwrap()).unwrap();

    // The same existing conflict-only Resolve surface must work without
    // creating a normal project route, or granting another file in Changes.
    let base = ok(&home, &broken, &["symbolic-ref", "--short", "HEAD"]);
    let cfg = fs::read_to_string(broken.join(CONFIG_PATH)).unwrap();
    let write_branch = |name: &str| {
        let mut value: Value = serde_json::from_str(&cfg).unwrap();
        value["name"] = json!(name);
        fs::write(
            broken.join(CONFIG_PATH),
            serde_json::to_string_pretty(&value).unwrap(),
        )
        .unwrap();
        fs::write(broken.join("sibling.md"), format!("{name}\n")).unwrap();
        ok(&home, &broken, &["add", "."]);
        ok(&home, &broken, &["commit", "-qm", name]);
    };
    ok(&home, &broken, &["checkout", "-qb", "incoming"]);
    write_branch("Incoming");
    ok(&home, &broken, &["checkout", "-q", &base]);
    write_branch("Ours");
    assert!(!git(&home, &broken, &["merge", "incoming"]).status.success());
    let sibling_conflict = fs::read(broken.join("sibling.md")).unwrap();
    // A synthetic modify/delete index conflict plus marker-shaped working
    // file must not let "incoming side" delete the registered config.
    let delete_base = ok(&home, &deleted, &["symbolic-ref", "--short", "HEAD"]);
    let delete_config = fs::read_to_string(deleted.join(CONFIG_PATH)).unwrap();
    ok(&home, &deleted, &["checkout", "-qb", "incoming-delete"]);
    ok(&home, &deleted, &["rm", CONFIG_PATH]);
    ok(&home, &deleted, &["commit", "-qm", "Delete incoming"]);
    ok(&home, &deleted, &["checkout", "-q", &delete_base]);
    let mut value: Value = serde_json::from_str(&delete_config).unwrap();
    value["name"] = json!("Updated");
    fs::write(
        deleted.join(CONFIG_PATH),
        serde_json::to_string_pretty(&value).unwrap(),
    )
    .unwrap();
    ok(&home, &deleted, &["add", CONFIG_PATH]);
    ok(&home, &deleted, &["commit", "-qm", "Local edit"]);
    assert!(
        !git(&home, &deleted, &["merge", "incoming-delete"])
            .status
            .success()
    );
    let delete_markers =
        b"<<<<<<< HEAD\n{\"name\":\"Updated\"}\n=======\n{}\n>>>>>>> incoming-delete\n";
    fs::write(deleted.join(CONFIG_PATH), delete_markers).unwrap();

    // A synthetic native catalogue proves the external terminal's exact
    // session cwd. No real provider executable or personal profile is used.
    let hermes_home = home.join(".hermes");
    let shell = root.join("fixture-shell");
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    svode_testkit::write_executable(&bin.join("hermes"), "#!/bin/sh\ncase \"$*\" in *--version*) printf 'Hermes Agent (2026.9.24)\\n';; *) exit 1;; esac\n").unwrap();
    // Both login probes must see the synthetic environment; the system
    // login profile may replace PATH before the fake Hermes is resolved.
    svode_testkit::write_executable(&shell, format!("#!/bin/sh\nexport HOME='{}'\nexport HERMES_HOME='{}'\nexport PATH='{}':\"$PATH\"\ncase \"$*\" in *SVODE_ENV*) printf '\\0SVODE_ENV\\0'; /usr/bin/env -0; exit ;; *SVODE_PATH*) printf '\\0SVODE_PATH\\0%s\\0' \"$PATH\"; exit ;; esac\nexec /bin/sh \"$@\"\n",home.display(),hermes_home.display(),bin.display())).unwrap();
    let setup = svode_agents::host::AgentSetupHost::new(&data, config.clone());
    for adapter in svode_core::agent_adapters::AgentAdapterKind::ALL {
        setup
            .set_choice(
                adapter.as_str(),
                adapter == svode_core::agent_adapters::AgentAdapterKind::Hermes,
            )
            .unwrap();
    }
    let db = hermes_home.join("state.db");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 600;
    let sql = svode_runtime::agent_sessions::test_support::hermes_session(
        "native-external",
        "cli",
        Some(first.join("notes").to_str().unwrap()),
        &format!("started_at={now}, last_activity_at={now}"),
    );
    tokio::task::spawn_blocking(move || {
        svode_runtime::agent_sessions::test_support::hermes_store(&db, &sql)
    })
    .await
    .unwrap();
    ensure_server_profile(&config);
    let mut process = Command::new(&binary)
        .arg("--project")
        .arg(&first)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
        .env("SHELL", &shell)
        .env("HERMES_HOME", &hermes_home)
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let routes = RemoteRoutes::client_only(config.clone());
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
    let route = open_registered("first", "first").await;
    let _other = open_registered("other", "other").await;
    let selected = alias.to_str().unwrap();
    let child = alias.join("notes");
    let actual_child = first.join("notes");
    let session = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let list = route
                .call("agent_sessions_list", json!({"projectPath":alias}), None)
                .await
                .unwrap();
            if let Some(session) = list["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["sourceSessionId"] == "native-external")
            {
                break session["id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    let native_cwd = NativeSource::SessionCwd {
        session_id: session.clone(),
        cwd: child.to_string_lossy().into_owned(),
    };
    assert_eq!(
        routes
            .native_source("first", Some(selected), native_cwd, 0, |path| Ok(
                path.to_path_buf()
            ))
            .await
            .unwrap(),
        actual_child
    );
    let foreign_cwd = NativeSource::SessionCwd {
        session_id: session,
        cwd: other.join("notes").to_string_lossy().into_owned(),
    };
    assert!(
        routes
            .native_source(
                "first",
                Some(selected),
                foreign_cwd,
                0,
                |_| -> Result<(), RuntimeError> { panic!("wrong session cwd") }
            )
            .await
            .is_err()
    );
    let capture = |path: &Path| Ok((path.to_path_buf(), fs::read(path).unwrap()));
    let project = routes
        .native_project("first", selected, None, |path| Ok(path.to_path_buf()))
        .await
        .unwrap();
    assert_eq!(project, first);
    assert_eq!(
        routes
            .native_project("home", selected, Some("first"), |path| Ok(path.to_owned()))
            .await
            .unwrap(),
        first
    );
    assert!(
        routes
            .native_project(
                "home",
                other.to_str().unwrap(),
                Some("first"),
                |_| -> Result<(), RuntimeError> { panic!("wrong project handoff") }
            )
            .await
            .is_err()
    );
    assert!(routes.window("home").is_none());
    let doc = NativeSource::Document {
        space_id: Some(child_id.clone()),
        target_path: "guide.pdf".into(),
    };
    // A paired owner connection, even on this fixture OS account, is not
    // same-device native authority. It may read bytes but never obtain a
    // physical host path to hand to its own OS.
    let mut bridge = Command::new(binary)
        .args(["stdio-bridge", "--join-only"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut output = tokio::io::BufReader::new(bridge.stdout.take().unwrap());
    svode_runtime::ssh_bridge::wait_for_ready(&mut output, Duration::from_secs(5))
        .await
        .unwrap();
    let paired = ChannelClient::connect_owner(
        tokio::io::join(output, bridge.stdin.take().unwrap()),
        svode_protocol::ClientHello {
            generations: svode_protocol::SUPPORTED_GENERATIONS,
            client_class: svode_protocol::ClientClass::Desktop,
            build: "native proof fixture".into(),
        },
        svode_core::runtime::identity::DeviceIdentity {
            id: uuid::Uuid::new_v4(),
            name: "Paired fixture".into(),
        },
        Some(route.machine_id()),
    )
    .await
    .unwrap();
    let foreign = paired
        .call(
            RequestAddress::Project {
                project: route.address.clone(),
            },
            "content_source_native_path",
            Map::from_iter([("source".into(), json!(doc.clone()))]),
        )
        .await;
    assert!(foreign.is_err());
    drop(paired);
    let _ = bridge.kill().await;

    let (path, bytes) = routes
        .native_source("first", Some(selected), doc.clone(), 0, capture)
        .await
        .unwrap();
    assert_eq!(path, actual_child.join("guide.pdf"));
    assert_eq!(bytes, b"%PDF-first");
    assert!(
        routes
            .native_source(
                "first",
                Some(other.to_str().unwrap()),
                doc.clone(),
                0,
                |_| -> Result<(), RuntimeError> { panic!("foreign copy handoff") }
            )
            .await
            .is_err()
    );
    let (_, picture) = routes
        .native_source(
            "first",
            Some(selected),
            NativeSource::Media {
                space_id: Some(child_id.clone()),
                target_path: "picture.png".into(),
            },
            0,
            capture,
        )
        .await
        .unwrap();
    assert_eq!(picture, b"image first");
    let (asset, _) = routes
        .native_source(
            "first",
            Some(selected),
            NativeSource::Asset {
                space_id: Some(child_id.clone()),
                document_path: "manual.md".into(),
                asset_path: "picture.png".into(),
            },
            0,
            capture,
        )
        .await
        .unwrap();
    assert_eq!(asset, actual_child.join("picture.png"));
    assert_eq!(
        routes
            .native_source(
                "first",
                Some(selected),
                NativeSource::Artifact {
                    owner_root: selected.into(),
                    canonical_artifact_path: child.to_string_lossy().into_owned()
                },
                0,
                |path| {
                    assert!(path.is_dir());
                    Ok(path.to_owned())
                }
            )
            .await
            .unwrap(),
        actual_child
    );
    let artifact = NativeSource::Artifact {
        owner_root: child.to_string_lossy().into_owned(),
        canonical_artifact_path: child.join("manual.md").to_string_lossy().into_owned(),
    };
    assert_eq!(
        routes
            .native_source("first", Some(selected), artifact, 0, capture)
            .await
            .unwrap()
            .1,
        b"fixture"
    );
    assert!(
        routes
            .native_source(
                "first",
                Some(selected),
                NativeSource::Artifact {
                    owner_root: child.to_string_lossy().into_owned(),
                    canonical_artifact_path: other
                        .join("notes/manual.md")
                        .to_string_lossy()
                        .into_owned()
                },
                0,
                |_| -> Result<(), RuntimeError> { panic!("outside owner handoff") }
            )
            .await
            .is_err()
    );
    let context = route
        .call(
            "agent_context_get_items",
            json!({"projectPath":alias,"spacePath":child}),
            None,
        )
        .await
        .unwrap();
    let item = context["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "skill" && row["name"] == "demo")
        .unwrap();
    let native_skill = NativeSource::Context {
        space_path: child.to_string_lossy().into_owned(),
        item_id: item["id"].as_str().unwrap().into(),
        generation: context["generation"].as_u64().unwrap(),
        relative: Some("guide.pdf".into()),
    };
    assert_eq!(
        routes
            .native_source("first", Some(selected), native_skill, 0, capture)
            .await
            .unwrap()
            .1,
        b"%PDF-skill first"
    );
    let descriptor = route.call("content_source_issue", json!({"projectPath":alias,"spaceId":child_id,"kind":"document","targetPath":"guide.pdf"}), None).await.unwrap();
    let token = descriptor["capabilityToken"].as_str().unwrap();
    let native = route.native_issued_path(token, false).await.unwrap();
    assert_eq!(native.path, actual_child.join("guide.pdf"));
    let extent = route.export_extent(token).await.unwrap();
    let destination = root.join("save copy.pdf");
    let mut exported = tokio::fs::File::create(&destination).await.unwrap();
    route
        .write_export(token, extent, &mut exported)
        .await
        .unwrap();
    drop(exported);
    assert_eq!(fs::read(destination).unwrap(), b"%PDF-first");
    fs::write(actual_child.join("guide.pdf"), b"%PDF-replaced").unwrap();
    assert!(native.require_current().is_err());
    assert!(route.native_issued_path(token, false).await.is_err());
    let proof = NativePathProof::inspect(&actual_child.join("guide.pdf"), false).unwrap();
    fs::rename(actual_child.join("guide.pdf"), actual_child.join("old.pdf")).unwrap();
    fs::write(actual_child.join("guide.pdf"), b"%PDF-replaced").unwrap();
    assert!(proof.require_current().is_err());
    routes.detach_window("first");
    assert!(
        routes
            .native_source(
                "first",
                Some(selected),
                doc,
                0,
                |_| -> Result<(), RuntimeError> { panic!("retired source handoff") }
            )
            .await
            .is_err()
    );

    let address = ProjectAddress {
        machine_id: route.address.machine_id,
        project_id: "broken".into(),
    };
    let opened = routes
        .open_local_registered_project(
            "repair",
            routes.local_host(JoinOnly).await.unwrap(),
            address.clone(),
            true,
        )
        .await
        .unwrap();
    assert!(matches!(
        opened,
        local::RegisteredLocalOpening::ConfigUnreadable { .. }
    ));
    assert!(routes.window("repair").is_none());
    let path = broken.to_str().unwrap();
    assert!(
        routes
            .route_call("repair", "git_status", &json!({"spacePath":broken}))
            .is_err()
    );
    let stamp = registry::find(&config, "broken")
        .unwrap()
        .unwrap()
        .last_opened;
    let sources = ContentSourceState::default();
    sources.revoke_consumer("repair");
    let epoch = sources.epoch("repair");
    let lease = routes
        .begin_config_repair("repair", "broken", path, epoch)
        .await
        .unwrap();
    for (operation, file) in [
        ("git_commit_file", CONFIG_PATH),
        ("git_resolve_conflict_file", "sibling.md"),
    ] {
        assert!(matches!(
            routes.repair_action("repair", operation, &json!({"spacePath":path, "path":file})),
            Err(RuntimeError::AddressDenied)
        ));
    }
    let retained = _other.connect().await.unwrap();
    for (action, canonical) in [
        (
            json!({"kind":"resolve","resolution":{"type":"side","side":"ours"}}),
            broken.clone(),
        ),
        (json!({"kind":"status"}), other.clone()),
    ] {
        assert!(
            retained
                .call(
                    RequestAddress::Host,
                    svode_protocol::routing::names::LOCAL_CONFIG_REPAIR_READ,
                    Map::from_iter([
                        ("address".into(), json!(address)),
                        ("expectedPath".into(), json!(broken)),
                        ("expectedCanonical".into(), json!(canonical)),
                        ("action".into(), action),
                    ])
                )
                .await
                .is_err()
        );
    }

    let status = routes
        .call_config_repair("repair", lease, epoch, ConfigRepairAction::Status)
        .await
        .unwrap();
    assert_eq!(status["files"].as_array().unwrap().len(), 1);
    assert_eq!(status["files"][0]["path"], CONFIG_PATH);
    // A real Changes status updates the renderer's Git store, which
    // automatically rechecks unreadable config. The same publication path
    // is used on window focus. Neither passive recheck replaces the exact
    // selection nor revokes the content epoch while repair is in flight.
    let before = routes.local_degraded.lock().unwrap()["repair"].clone();
    let refresh = || async {
        let recheck = routes.local_degraded.lock().unwrap()["repair"].recheck();
        let attempt = routes.begin_copy_opening("repair");
        let outcome = routes
            .prepare_local_opening(
                "repair",
                routes.local_host(JoinOnly).await.unwrap(),
                local::OpeningIntent::Registered {
                    address: address.clone(),
                    record_open: false,
                    recheck: Some(recheck.clone()),
                },
                None,
            )
            .await
            .unwrap();
        routes.finish_copy_opening("repair", attempt, || {
            routes.publish_local_opening("repair", &outcome, Some(&recheck), || {
                sources.revoke_consumer("repair");
            })
        })
    };
    let (rechecked, read) = tokio::join!(
        refresh(),
        routes.call_config_repair("repair", lease, epoch, ConfigRepairAction::ConflictFile)
    );
    assert!(rechecked.unwrap());
    assert_eq!(read.unwrap()["path"], CONFIG_PATH);
    assert!(refresh().await.unwrap());
    let after = routes.local_degraded.lock().unwrap()["repair"].clone();
    assert_eq!(before.generation, after.generation);
    assert!(Arc::ptr_eq(
        before.repair.as_ref().unwrap(),
        after.repair.as_ref().unwrap()
    ));
    assert_eq!(sources.epoch("repair"), epoch);
    assert!(routes.window("repair").is_none());

    let kinds = routes
        .call_config_repair("repair", lease, epoch, ConfigRepairAction::ConflictKinds)
        .await
        .unwrap();
    assert_eq!(kinds.as_array().unwrap().len(), 1);
    let conflict = routes
        .call_config_repair("repair", lease, epoch, ConfigRepairAction::ConflictFile)
        .await
        .unwrap();
    assert_eq!(conflict["path"], CONFIG_PATH);
    assert!(
        routes
            .call_config_repair("repair", lease, epoch + 1, ConfigRepairAction::ConflictFile)
            .await
            .is_err()
    );
    let reveal = routes
        .native_source(
            "repair",
            Some(path),
            NativeSource::Artifact {
                owner_root: path.into(),
                canonical_artifact_path: broken.join(CONFIG_PATH).to_string_lossy().into_owned(),
            },
            epoch,
            capture,
        )
        .await
        .unwrap();
    assert_eq!(reveal.0, broken.join(CONFIG_PATH));
    assert!(
        routes
            .native_source(
                "repair",
                Some(path),
                NativeSource::Artifact {
                    owner_root: path.into(),
                    canonical_artifact_path: broken
                        .join("sibling.md")
                        .to_string_lossy()
                        .into_owned()
                },
                epoch,
                |_| -> Result<(), RuntimeError> { panic!("unrelated repair reveal") }
            )
            .await
            .is_err()
    );
    // A genuine renderer revocation is not a same-source passive recheck.
    // The retained admission cannot authorize new renderer reads or reveals.
    sources.revoke_consumer("repair");
    let next_epoch = sources.epoch("repair");
    assert!(refresh().await.unwrap());
    assert!(matches!(
        routes
            .call_config_repair(
                "repair",
                lease,
                next_epoch,
                ConfigRepairAction::ConflictFile
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        routes
            .native_source(
                "repair",
                Some(path),
                NativeSource::Artifact {
                    owner_root: path.into(),
                    canonical_artifact_path: broken
                        .join(CONFIG_PATH)
                        .to_string_lossy()
                        .into_owned(),
                },
                next_epoch,
                |_| -> Result<(), RuntimeError> { panic!("stale renderer repair reveal") }
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let lease = routes
        .begin_config_repair("repair", "broken", path, next_epoch)
        .await
        .unwrap();

    // A changed unreadable reason is a new degraded admission, even for
    // the same registered path. Repair remains exact and no stale token
    // survives an external write or restoration to another conflict.
    let config_path = broken.join(CONFIG_PATH);
    let markers = fs::read(&config_path).unwrap();
    let stages = ok(&home, &broken, &["ls-files", "-u"]);
    fs::write(&config_path, b"{").unwrap();
    assert!(!refresh().await.unwrap());
    assert_ne!(
        routes.local_degraded.lock().unwrap()["repair"].generation,
        after.generation
    );
    assert!(
        routes.local_degraded.lock().unwrap()["repair"]
            .repair
            .is_none()
    );
    assert!(
        routes
            .call_config_repair(
                "repair",
                lease,
                sources.epoch("repair"),
                ConfigRepairAction::ConflictFile
            )
            .await
            .is_err()
    );
    fs::write(&config_path, &markers).unwrap();
    assert!(!refresh().await.unwrap());
    assert_eq!(ok(&home, &broken, &["ls-files", "-u"]), stages);

    // A late recheck must not reuse a newer explicit same-path selection.
    let superseded = routes.local_degraded.lock().unwrap()["repair"].recheck();
    let stale_opening = routes
        .prepare_local_opening(
            "repair",
            routes.local_host(JoinOnly).await.unwrap(),
            local::OpeningIntent::Registered {
                address: address.clone(),
                record_open: false,
                recheck: Some(superseded.clone()),
            },
            None,
        )
        .await
        .unwrap();
    routes
        .open_local_registered_project(
            "repair",
            routes.local_host(JoinOnly).await.unwrap(),
            address.clone(),
            false,
        )
        .await
        .unwrap();
    assert!(matches!(
        routes.publish_local_opening("repair", &stale_opening, Some(&superseded), || panic!(
            "retired recheck published"
        )),
        Err(RuntimeError::AddressDenied)
    ));
    sources.revoke_consumer("repair");
    let epoch = sources.epoch("repair");
    let lease = routes
        .begin_config_repair("repair", "broken", path, epoch)
        .await
        .unwrap();
    let reveal = routes
        .native_source(
            "repair",
            Some(path),
            NativeSource::Artifact {
                owner_root: path.into(),
                canonical_artifact_path: config_path.to_string_lossy().into_owned(),
            },
            epoch,
            capture,
        )
        .await
        .unwrap();
    assert_eq!(reveal.0, config_path);
    // The conflict bytes haven't changed: original CAS version still applies.
    assert_eq!(fs::read(&config_path).unwrap(), markers);
    let choices = vec![PlaceChoice::Ours; conflict["places"]["places"].as_array().unwrap().len()];
    let stale = routes
        .call_config_repair(
            "repair",
            lease,
            epoch,
            ConfigRepairAction::Resolve {
                resolution: FileResolution::Places {
                    version: "changed".into(),
                    choices: choices.clone(),
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(stale["type"], "unresolved");
    let resolved = routes
        .call_config_repair(
            "repair",
            lease,
            epoch,
            routes.repair_action("repair", "git_resolve_conflict_file", &json!({
                "spacePath":path,
                "path":CONFIG_PATH,
                "resolution":{"type":"places", "version":conflict["version"], "choices":choices}
            })).unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(resolved["type"], "unresolved", "{resolved:?}");
    assert_eq!(
        svode_core::space_config::read(&broken).unwrap().name,
        "Ours"
    );
    assert_eq!(
        fs::read(broken.join("sibling.md")).unwrap(),
        sibling_conflict
    );
    assert!(routes.window("repair").is_none());
    let repaired = routes
        .recheck_local_registered_project("repair", routes.local_host(JoinOnly).await.unwrap())
        .await
        .unwrap();
    assert!(matches!(
        repaired,
        local::RegisteredLocalOpening::Opened { .. }
    ));
    assert_eq!(
        registry::find(&config, "broken")
            .unwrap()
            .unwrap()
            .last_opened,
        stamp
    );
    assert!(
        routes
            .call_config_repair("repair", lease, epoch, ConfigRepairAction::Status)
            .await
            .is_err()
    );

    let delete_address = ProjectAddress {
        machine_id: route.address.machine_id,
        project_id: "deleted".into(),
    };
    let delete_opened = routes
        .open_local_registered_project(
            "delete-check",
            routes.local_host(JoinOnly).await.unwrap(),
            delete_address,
            true,
        )
        .await
        .unwrap();
    assert!(matches!(
        delete_opened,
        local::RegisteredLocalOpening::ConfigUnreadable { .. }
    ));
    let delete_path = deleted.to_str().unwrap();
    // Protected config repair rejects modify/delete conflicts upfront at
    // `begin_config_repair` (or on resolve), never allowing deletion of `.svode/config.json`.
    match routes
        .begin_config_repair("delete-check", "deleted", delete_path, 3)
        .await
    {
        Err(RuntimeError::AddressDenied) => {}
        Ok(delete_lease) => {
            assert!(
                routes
                    .call_config_repair(
                        "delete-check",
                        delete_lease,
                        3,
                        ConfigRepairAction::Resolve {
                            resolution: FileResolution::Side { side: Side::Theirs },
                        }
                    )
                    .await
                    .is_err()
            );
        }
        other => panic!("unexpected modify/delete repair admission: {other:?}"),
    }
    assert_eq!(fs::read(deleted.join(CONFIG_PATH)).unwrap(), delete_markers);
    assert!(routes.window("delete-check").is_none());
    process.kill().await.unwrap();
}
