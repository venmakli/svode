use super::*;
use crate::project_runtime::ProjectRuntime;

pub(super) fn prepared_host<'a>(
    native: &'a NativeFixture,
    projects: &'a ProjectRuntime,
) -> PreparedTerminalHost<'a> {
    PreparedTerminalHost::new(
        &native.fixture.host,
        &native.fixture.owner,
        projects,
        &native.fixture.lifecycle,
    )
}

pub(super) fn prepared_start(
    native: &NativeFixture,
    host: PreparedTerminalHost<'_>,
    session: TerminalSession,
    spawn: AgentTerminalSpawn,
) -> ManagedTerminalCommandWitness {
    let mut witness = None;
    native
        .fixture
        .manager
        .start_agent_command_observed_with_host(session, spawn, host, |accepted| {
            witness = Some(accepted);
            Ok(())
        })
        .unwrap();
    witness.unwrap()
}

pub(super) fn has_host_peer(
    native: &NativeFixture,
    host: PreparedTerminalHost<'_>,
    witness: &ManagedTerminalCommandWitness,
    peer: &AcceptedAgent,
) -> bool {
    native
        .fixture
        .manager
        .is_current_accepted_terminal_peer(witness, host, peer)
}

fn retarget_project(native: &NativeFixture, path: &Path) {
    let config = native.fixture.host.config_dir();
    let mut records = svode_core::project::registry::read(config).unwrap();
    records
        .spaces
        .iter_mut()
        .find(|entry| entry.id == native.fixture.project.address.project_id)
        .unwrap()
        .path = path.to_string_lossy().into_owned();
    svode_core::project::registry::write(config, &records).unwrap();
}

fn same_label_lifecycle(native: &NativeFixture) -> Lifecycle {
    Lifecycle::new(
        native.fixture.host.identity().instance_id,
        Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Foreground,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::ForegroundProcess,
            action: OwnerAction::ConnectExplicitly,
        },
    )
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_terminal_host_binding_exact_source_and_same_finished_hold() {
    if !in_clean_fixture_shell(
        "host_binding::native_terminal_host_binding_exact_source_and_same_finished_hold",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new_for(Placement::Standalone);
    let mut listener = native.listen().await;
    let root = &native.fixture.project.root;
    let projects = ProjectRuntime::default();
    // Register and then retain the real physical claim through the very
    // same ProjectRuntime::hold_project path as standalone terminal_hold.
    let preparation = projects
        .preparation_claim(root, native.fixture.owner.claim_project(root).unwrap())
        .unwrap();
    let retained = projects.hold_project(root).unwrap();
    let hold = TerminalProjectHold::Standalone(retained);
    let original = Arc::downgrade(&hold.clone().into_turn_hold());
    let original_for_finish = original.clone();
    let (publish, finished) = mpsc::channel();
    let terminal_host = TerminalHost {
        finished: Arc::new(move |_id, hold| {
            // The callback receives the same Arc allocation, not a newly
            // acquired/reconstructed physical hold; only a weak witness is
            // retained by the test.
            let hold = hold.unwrap();
            let same = Arc::downgrade(&hold).ptr_eq(&original_for_finish);
            drop(hold);
            publish.send(same).unwrap();
        }),
        ..Default::default()
    };
    let work = native.fixture.work();
    let accepted_work = native.fixture.lifecycle.status().work;
    assert_eq!(accepted_work.len(), 1);
    let spawn = native.spawn_direct("host-exact");
    let session = native.pty_with_hold(&spawn, terminal_host, Some(hold), Some(work));
    let context = prepared_host(&native, &projects);
    let witness = prepared_start(&native, context, session.clone(), spawn.clone());
    let peer = accept(&mut listener).await;
    assert!(has_host_peer(&native, context, &witness, &peer));
    assert_eq!(native.fixture.lifecycle.status().work, accepted_work);

    // Same project/claim in a different runtime composition is not the
    // original ProjectRuntime that retained this terminal's typed hold.
    let other_projects = ProjectRuntime::default();
    let other_preparation = other_projects
        .preparation_claim(root, native.fixture.owner.claim_project(root).unwrap())
        .unwrap();
    assert!(!has_host_peer(
        &native,
        prepared_host(&native, &other_projects),
        &witness,
        &peer
    ));
    drop(other_preparation);
    let foreign = same_label_lifecycle(&native);
    let foreign_work = foreign
        .admit(Work::Operation {
            operation: "terminal".into(),
            address: RequestAddress::Project {
                project: native.fixture.project.address.clone(),
            },
        })
        .unwrap();
    assert!(!has_host_peer(
        &native,
        PreparedTerminalHost::new(
            &native.fixture.host,
            &native.fixture.owner,
            &projects,
            &foreign,
        ),
        &witness,
        &peer
    ));
    drop(foreign_work);
    let foreign_owner = Fixture::new();
    assert!(!has_host_peer(
        &native,
        PreparedTerminalHost::new(
            &native.fixture.host,
            &foreign_owner.owner,
            &projects,
            &native.fixture.lifecycle,
        ),
        &witness,
        &peer
    ));
    assert!(has_host_peer(&native, context, &witness, &peer));

    // Current native command and socket do not confer a physical source
    // once the logical registry entry points to a different directory.
    let other = native.fixture._temp.path().join("other project");
    fs::create_dir_all(other.join(".svode")).unwrap();
    fs::write(other.join(".svode/config.json"), r#"{"name":"Other"}"#).unwrap();
    retarget_project(&native, &other);
    assert!(native.has_peer(&witness, &peer)); // independent direct native evidence
    assert!(!has_host_peer(&native, context, &witness, &peer));
    retarget_project(&native, root);
    assert!(has_host_peer(&native, context, &witness, &peer));
    let parked = native.fixture.cwd.with_file_name("parked directory");
    fs::rename(&native.fixture.cwd, &parked).unwrap();
    fs::create_dir(&native.fixture.cwd).unwrap();
    assert!(!has_host_peer(&native, context, &witness, &peer));
    fs::remove_dir(&native.fixture.cwd).unwrap();
    fs::rename(&parked, &native.fixture.cwd).unwrap();
    assert!(has_host_peer(&native, context, &witness, &peer));

    // Removing the actual runtime's retained-project membership cannot be
    // repaired just because the physical lock remains held by the PTY.
    drop(preparation);
    assert!(projects.hold_project(root).is_none());
    assert!(native.fixture.owner.project_owner(root).unwrap().is_some());
    assert!(!has_host_peer(&native, context, &witness, &peer));
    drop(peer);
    wait_for(&native.fixture.marker("host-exact"), "ran\n");
    native.fixture.manager.kill(&session.pty_id).unwrap();
    assert!(finished.recv_timeout(Duration::from_secs(5)).unwrap());
    assert!(original.upgrade().is_none());
    assert_eq!(native.fixture.owner.project_owner(root).unwrap(), None);
    assert!(native.fixture.lifecycle.status().work.is_empty());
    assert!(witness.facts().is_none());
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_terminal_host_binding_rejects_other_work_and_later_command() {
    if !in_clean_fixture_shell(
        "host_binding::native_terminal_host_binding_rejects_other_work_and_later_command",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new_for(Placement::Standalone);
    let mut listener = native.listen().await;
    let root = &native.fixture.project.root;
    let projects = ProjectRuntime::default();
    let _preparation = projects
        .preparation_claim(root, native.fixture.owner.claim_project(root).unwrap())
        .unwrap();
    let context = prepared_host(&native, &projects);
    let spawn = native.spawn_direct("later-host");
    let session = native.pty_with_hold(
        &spawn,
        TerminalHost::default(),
        Some(TerminalProjectHold::Standalone(
            projects.hold_project(root).unwrap(),
        )),
        Some(native.fixture.work()),
    );
    let witness = prepared_start(&native, context, session.clone(), spawn.clone());
    let peer = accept(&mut listener).await;
    assert!(has_host_peer(&native, context, &witness, &peer));
    let other_work = native.fixture.work();
    // Another terminal's same-shaped Work must not replace the held
    // generation in this fixture's actual TerminalProcess.
    let original = {
        let mut sessions = native.fixture.manager.sessions.lock().unwrap();
        sessions
            .get_mut(&session.pty_id)
            .unwrap()
            ._work
            .replace(other_work)
            .unwrap()
    };
    assert!(!has_host_peer(&native, context, &witness, &peer));
    let other_work = {
        let mut sessions = native.fixture.manager.sessions.lock().unwrap();
        sessions
            .get_mut(&session.pty_id)
            .unwrap()
            ._work
            .replace(original)
            .unwrap()
    };
    drop(other_work);
    assert!(has_host_peer(&native, context, &witness, &peer));

    // A normal outcome returns to the same shell and retained terminal Work.
    // Only the original direct command generation can have native evidence.
    drop(peer);
    wait_for(&native.fixture.marker("later-host"), "ran\n");
    assert_eq!(native.fixture.lifecycle.status().work.len(), 1);
    native
        .fixture
        .manager
        .write(
            &session.pty_id,
            &agent_initial_shell_input(&spawn.command.program, &spawn.command.args),
        )
        .unwrap();
    let later = accept(&mut listener).await;
    assert!(!has_host_peer(&native, context, &witness, &later));
    drop(later);
    wait_for(&native.fixture.marker("later-host"), "ran\nran\n");
    native.fixture.manager.kill(&session.pty_id).unwrap();
    assert!(native.fixture.lifecycle.status().work.is_empty());
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_terminal_host_binding_refuses_missing_embedded_or_wrong_admission_before_write() {
    if !in_clean_fixture_shell(
        "host_binding::native_terminal_host_binding_refuses_missing_embedded_or_wrong_admission_before_write",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new_for(Placement::Standalone);
    let root = &native.fixture.project.root;
    let projects = ProjectRuntime::default();
    let _preparation = projects
        .preparation_claim(root, native.fixture.owner.claim_project(root).unwrap())
        .unwrap();
    let foreign = same_label_lifecycle(&native);
    let other_projects = ProjectRuntime::default();
    let _other_preparation = other_projects
        .preparation_claim(root, native.fixture.owner.claim_project(root).unwrap())
        .unwrap();
    let context = prepared_host(&native, &projects);
    let typed = || {
        Some(TerminalProjectHold::Standalone(
            projects.hold_project(root).unwrap(),
        ))
    };
    let address = RequestAddress::Project {
        project: native.fixture.project.address.clone(),
    };
    for (name, hold, work) in [
        ("no-work", typed(), None),
        (
            "embedded",
            Some(TerminalProjectHold::Embedded(Arc::new(
                native.fixture.owner.claim_project(root).unwrap(),
            ))),
            Some(native.fixture.work()),
        ),
        ("no-claim", None, Some(native.fixture.work())),
        (
            "foreign-project-runtime",
            Some(TerminalProjectHold::Standalone(
                other_projects.hold_project(root).unwrap(),
            )),
            Some(native.fixture.work()),
        ),
        (
            "space-operation",
            typed(),
            Some(
                native
                    .fixture
                    .lifecycle
                    .admit(Work::Operation {
                        operation: "terminal".into(),
                        address: RequestAddress::Space {
                            project: native.fixture.project.address.clone(),
                            space_id: Some("child".into()),
                        },
                    })
                    .unwrap(),
            ),
        ),
        (
            "other-operation",
            typed(),
            Some(
                native
                    .fixture
                    .lifecycle
                    .admit(Work::Operation {
                        operation: "read".into(),
                        address: address.clone(),
                    })
                    .unwrap(),
            ),
        ),
        (
            "foreign-work",
            typed(),
            Some(
                foreign
                    .admit(Work::Operation {
                        operation: "terminal".into(),
                        address: address.clone(),
                    })
                    .unwrap(),
            ),
        ),
        (
            "readback",
            typed(),
            Some(
                native
                    .fixture
                    .lifecycle
                    .admit_project_observation("terminal".into(), address.clone())
                    .unwrap(),
            ),
        ),
        (
            "maintenance",
            typed(),
            Some(
                native
                    .fixture
                    .lifecycle
                    .admit_project_maintenance(native.fixture.project.address.clone(), "terminal")
                    .unwrap(),
            ),
        ),
    ] {
        let spawn = native.spawn_direct(name);
        let session = native.pty_with_hold(&spawn, TerminalHost::default(), hold, work);
        assert!(
            native
                .fixture
                .manager
                .start_agent_command_observed_with_host(
                    session.clone(),
                    spawn,
                    context,
                    |_| panic!("invalid held Work/claim cannot reach generated admission"),
                )
                .is_err()
        );
        assert!(!native.fixture.marker(name).exists());
        native.fixture.manager.kill(&session.pty_id).unwrap();
    }

    // The generated fact's original addressed Space cannot silently change
    // while the shell/claim/command remain in place before the single write.
    let spawn = native.spawn_direct("space-retarget");
    let session = native.pty_with_hold(
        &spawn,
        TerminalHost::default(),
        typed(),
        Some(native.fixture.work()),
    );
    let project_config = root.join(".svode/config.json");
    let before = fs::read(&project_config).unwrap();
    fs::write(
        &project_config,
        r#"{"name":"Project","spaces":[{"id":"retargeted","path":"Space"}]}"#,
    )
    .unwrap();
    assert!(
        native
            .fixture
            .manager
            .start_agent_command_observed_with_host(session.clone(), spawn, context, |_| panic!(
                "different registered Space"
            ),)
            .is_err()
    );
    assert!(!native.fixture.marker("space-retarget").exists());
    fs::write(&project_config, before).unwrap();
    native.fixture.manager.kill(&session.pty_id).unwrap();

    // Ordinary native-only evidence remains distinct and compatible with
    // an embedded/erased hold; it never gains the prepared host proof.
    let mut listener = native.listen().await;
    let spawn = native.spawn_direct("bare");
    let session = native.pty(&spawn);
    let witness = native.fixture.observed(session.clone(), spawn);
    let peer = accept(&mut listener).await;
    assert!(native.has_peer(&witness, &peer));
    assert!(!has_host_peer(&native, context, &witness, &peer));
    drop(peer);
    wait_for(&native.fixture.marker("bare"), "ran\n");
    native.fixture.manager.kill(&session.pty_id).unwrap();

    // Generic panel has no generated command generation even under the
    // actual typed project and terminal Operation Work.
    let panel = native
        .fixture
        .manager
        .spawn_panel(
            TerminalHost::default(),
            native.fixture.project.clone(),
            root.to_str().unwrap().to_owned(),
            80,
            24,
            typed(),
            Some(native.fixture.work()),
        )
        .unwrap();
    assert!(
        native
            .fixture
            .manager
            .start_agent_command_observed_with_host(
                panel.session.clone(),
                native.spawn_direct("generic-host"),
                context,
                |_| panic!("generic shell cannot mint host binding"),
            )
            .is_err()
    );
    native.fixture.manager.kill(&panel.session.pty_id).unwrap();
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_terminal_host_binding_rechecks_owner_before_same_generated_write() {
    if !in_clean_fixture_shell(
        "host_binding::native_terminal_host_binding_rechecks_owner_before_same_generated_write",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new_for(Placement::Standalone);
    let root = &native.fixture.project.root;
    let projects = ProjectRuntime::default();
    let _preparation = projects
        .preparation_claim(root, native.fixture.owner.claim_project(root).unwrap())
        .unwrap();
    let context = prepared_host(&native, &projects);
    let spawn = native.spawn_direct("stopped-before-write");
    let session = native.pty_with_hold(
        &spawn,
        TerminalHost::default(),
        Some(TerminalProjectHold::Standalone(
            projects.hold_project(root).unwrap(),
        )),
        Some(native.fixture.work()),
    );
    let confirmation = native.fixture.lifecycle.status().confirmation;
    let mut witness = None;
    assert!(
        native
            .fixture
            .manager
            .start_agent_command_observed_with_host(session.clone(), spawn, context, |accepted| {
                // A real accepted Stop/Update cut invalidates the Work during
                // the synchronous pre-write callback; recheck before the queue.
                assert!(
                    native
                        .fixture
                        .lifecycle
                        .stop_for_update(Some(&confirmation))
                );
                witness = Some(accepted);
                Ok(())
            },)
            .is_err()
    );
    assert!(witness.unwrap().facts().is_none());
    assert!(!native.fixture.marker("stopped-before-write").exists());
    native.fixture.manager.kill(&session.pty_id).unwrap();
}
