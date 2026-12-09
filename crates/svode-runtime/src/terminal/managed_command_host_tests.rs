use super::*;
use crate::local::AcceptedNativeCandidate;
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

async fn prepared_listener(native: &NativeFixture) -> AgentListener {
    AgentListener::bind_prepared(
        native.fixture.host.clone(),
        &native.fixture.owner,
        &native.fixture.lifecycle,
    )
    .await
    .unwrap()
}

pub(super) fn hosted_pty(
    native: &NativeFixture,
    projects: &ProjectRuntime,
    spawn: &AgentTerminalSpawn,
) -> TerminalSession {
    native.pty_with_hold(
        spawn,
        TerminalHost::default(),
        Some(TerminalProjectHold::Standalone(
            projects.hold_project(&native.fixture.project.root).unwrap(),
        )),
        Some(native.fixture.work()),
    )
}

fn publication_for(peer: &AcceptedAgent, work_id: u64) -> AcceptedTerminalPublication {
    peer.terminal_publications()
        .unwrap()
        .iter()
        .find(|publication| publication.work_id() == work_id)
        .expect("actual original terminal Work publication")
        .clone()
}

async fn native_union<'a>(
    native: &NativeFixture,
    projects: &ProjectRuntime,
    agents: &svode_agents::AgentRuntime,
    peer: &'a AcceptedAgent,
) -> Option<AcceptedNativeCandidate<'a>> {
    let fixture = &native.fixture;
    peer.unique_current_native_candidate(
        &fixture.host,
        &fixture.lifecycle,
        &fixture.owner,
        projects,
        agents,
        &fixture.manager,
    )
    .await
}

fn pause_at_capture(
    native: &NativeFixture,
    projects: Arc<ProjectRuntime>,
    session: TerminalSession,
    spawn: AgentTerminalSpawn,
) -> (
    mpsc::Receiver<()>,
    mpsc::SyncSender<()>,
    thread::JoinHandle<Result<(), AppError>>,
) {
    let manager = native.fixture.manager.clone();
    let host = native.fixture.host.clone();
    let owner = native.fixture.owner.clone();
    let lifecycle = native.fixture.lifecycle.clone();
    let (sampled, at_sample) = mpsc::sync_channel(1);
    let (release, released) = mpsc::sync_channel(1);
    let start = thread::spawn(move || {
        let context = PreparedTerminalHost::new(&host, &owner, &projects, &lifecycle);
        manager.start_agent_command_inner(
            session,
            spawn,
            Some(|_| Ok(())),
            Some(context),
            Some(&|| {
                sampled.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(15)).unwrap();
            }),
        )
    });
    (at_sample, release, start)
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn actual_terminal_publication_snapshot_same_peer_and_two_work() {
    if !in_clean_fixture_shell(
        "host_binding::actual_terminal_publication_snapshot_same_peer_and_two_work",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new_for(Placement::Standalone);
    let mut listener = prepared_listener(&native).await;
    let fixture = &native.fixture;
    let root = &fixture.project.root;
    let projects = Arc::new(ProjectRuntime::default());
    let agents = svode_agents::AgentRuntime::default();
    let _preparation = projects
        .preparation_claim(root, fixture.owner.claim_project(root).unwrap())
        .unwrap();
    let context = prepared_host(&native, &projects);
    let mut spawn = native.spawn_direct("repeat-peer");
    let late_gate = fixture.marker("late-request");
    spawn.command.args.extend([
        "repeat-peer".to_owned(),
        late_gate.to_str().unwrap().to_owned(),
    ]);
    let session = hosted_pty(&native, &projects, &spawn);
    let first_work = fixture.lifecycle.status().work[0].id;
    let (sampled, release, start) =
        pause_at_capture(&native, projects.clone(), session.clone(), spawn.clone());
    sampled.recv_timeout(Duration::from_secs(5)).unwrap();
    // The actual direct CLI ran and connected a real native descendant.
    // Capture has been positively sampled but its original WorkEntry
    // publication is not yet committed at this actual accept.
    let early = accept(&mut listener).await;
    assert!(early.ordinary_publications().unwrap().is_empty());
    assert!(early.terminal_publications().unwrap().is_empty());
    assert_eq!(fixture.lifecycle.status().work.len(), 1);
    release.send(()).unwrap();
    start.join().unwrap().unwrap();

    fs::write(&late_gate, "").unwrap();
    let late = accept(&mut listener).await;
    let instance = fixture.host.identity().instance_id;
    assert!(early.native_peer(instance).is_some());
    assert!(early.native_peer(instance) == late.native_peer(instance));
    assert_eq!(late.terminal_publications().unwrap().len(), 1);
    let first = publication_for(&late, first_work);
    assert_eq!(first.command().pty_id(), &session.pty_id);
    let facts = first.command().facts().unwrap();
    assert_eq!(facts.args, spawn.command.args);
    assert_eq!(facts.program, spawn.command.program);
    assert!(late.matches_current_terminal_peer(&first, &fixture.manager, context));
    assert!(
        native_union(&native, &projects, &agents, &early)
            .await
            .is_none()
    );
    assert!(
        matches!(native_union(&native, &projects, &agents, &late).await,
        Some(AcceptedNativeCandidate::Terminal(w)) if w.same_publication(&first))
    );
    assert!(!early.matches_current_terminal_peer(&first, &fixture.manager, context));
    assert!(early.terminal_publications().unwrap().is_empty());

    // Two actual independent direct jobs/Work entries, no session or
    // shell-name heuristics. The second request sees the coherent current
    // snapshot, the original request cannot be refreshed with its peer.
    let second_spawn = native.spawn_direct("second-publication");
    let second_session = hosted_pty(&native, &projects, &second_spawn);
    let second_work = fixture
        .lifecycle
        .status()
        .work
        .iter()
        .find(|work| work.id != first_work)
        .unwrap()
        .id;
    prepared_start(&native, context, second_session.clone(), second_spawn);
    let second_peer = accept(&mut listener).await;
    assert_eq!(second_peer.terminal_publications().unwrap().len(), 2);
    let second = publication_for(&second_peer, second_work);
    assert!(fixture.lifecycle.matches_terminal_publication(&first));
    assert!(fixture.lifecycle.matches_terminal_publication(&second));
    assert!(second_peer.matches_current_terminal_peer(&second, &fixture.manager, context));
    assert!(!second_peer.matches_current_terminal_peer(&first, &fixture.manager, context));
    assert!(!late.matches_current_terminal_peer(&second, &fixture.manager, context));
    assert!(late.matches_current_terminal_peer(&first, &fixture.manager, context));
    assert_eq!(late.terminal_publications().unwrap().len(), 1);
    assert!(
        matches!(native_union(&native, &projects, &agents, &second_peer).await,
        Some(AcceptedNativeCandidate::Terminal(w)) if w.same_publication(&second))
    );

    let _foreign_socket = tokio::net::UnixStream::connect(&native.endpoint)
        .await
        .unwrap();
    let foreign = accept(&mut listener).await;
    assert_eq!(foreign.terminal_publications().unwrap().len(), 2);
    assert!(!foreign.matches_current_terminal_peer(&first, &fixture.manager, context));
    assert!(!foreign.matches_current_terminal_peer(&second, &fixture.manager, context));
    assert!(
        native_union(&native, &projects, &agents, &foreign)
            .await
            .is_none()
    );
    assert!(late.matches_current_terminal_peer(&first, &fixture.manager, context));

    fs::write(native.stop_file("repeat-peer"), "").unwrap();
    wait_for(&fixture.marker("repeat-peer"), "ran\n");
    fs::write(native.stop_file("second-publication"), "").unwrap();
    wait_for(&fixture.marker("second-publication"), "ran\n");
    // The persistent shells still own their Work, but the actual command
    // and peers do not. Snapshots retain no shell or Work hold.
    assert_eq!(fixture.lifecycle.status().work.len(), 2);
    assert!(!late.matches_current_terminal_peer(&first, &fixture.manager, context));
    assert!(!second_peer.matches_current_terminal_peer(&second, &fixture.manager, context));
    assert!(
        native_union(&native, &projects, &agents, &late)
            .await
            .is_none()
    );
    assert!(
        native_union(&native, &projects, &agents, &second_peer)
            .await
            .is_none()
    );
    fixture.manager.kill(&session.pty_id).unwrap();
    fixture.manager.kill(&second_session.pty_id).unwrap();
    assert!(fixture.lifecycle.status().work.is_empty());
    assert!(!fixture.lifecycle.matches_terminal_publication(&first));
    assert!(!fixture.lifecycle.matches_terminal_publication(&second));
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn actual_terminal_publication_retarget_exit_and_same_literal_reentry_refuse() {
    if !in_clean_fixture_shell(
        "host_binding::actual_terminal_publication_retarget_exit_and_same_literal_reentry_refuse",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new_for(Placement::Standalone);
    let mut listener = prepared_listener(&native).await;
    let fixture = &native.fixture;
    let root = &fixture.project.root;
    let projects = ProjectRuntime::default();
    let agents = svode_agents::AgentRuntime::default();
    let _preparation = projects
        .preparation_claim(root, fixture.owner.claim_project(root).unwrap())
        .unwrap();
    let context = prepared_host(&native, &projects);
    let spawn = native.spawn_direct("original");
    let session = hosted_pty(&native, &projects, &spawn);
    let work_id = fixture.lifecycle.status().work[0].id;
    let witness = prepared_start(&native, context, session.clone(), spawn.clone());
    let peer = accept(&mut listener).await;
    let publication = publication_for(&peer, work_id);
    assert!(peer.matches_current_terminal_peer(&publication, &fixture.manager, context));
    assert!(
        native_union(&native, &projects, &agents, &peer)
            .await
            .is_some()
    );

    let other_projects = ProjectRuntime::default();
    let _other_preparation = other_projects
        .preparation_claim(root, fixture.owner.claim_project(root).unwrap())
        .unwrap();
    assert!(!peer.matches_current_terminal_peer(
        &publication,
        &fixture.manager,
        prepared_host(&native, &other_projects)
    ));
    let same_label = same_label_lifecycle(&native);
    assert!(!peer.matches_current_terminal_peer(
        &publication,
        &fixture.manager,
        PreparedTerminalHost::new(&fixture.host, &fixture.owner, &projects, &same_label)
    ));

    let other = fixture._temp.path().join("alternate project");
    fs::create_dir_all(other.join(".svode")).unwrap();
    fs::write(other.join(".svode/config.json"), r#"{"name":"Other"}"#).unwrap();
    retarget_project(&native, &other);
    assert!(native.has_peer(&witness, &peer));
    assert!(!peer.matches_current_terminal_peer(&publication, &fixture.manager, context));
    assert!(
        native_union(&native, &projects, &agents, &peer)
            .await
            .is_none()
    );
    retarget_project(&native, root);
    assert!(peer.matches_current_terminal_peer(&publication, &fixture.manager, context));
    assert!(
        native_union(&native, &projects, &agents, &peer)
            .await
            .is_some()
    );

    let parked = fixture.cwd.with_file_name("parked");
    fs::rename(&fixture.cwd, &parked).unwrap();
    fs::create_dir(&fixture.cwd).unwrap();
    assert!(!peer.matches_current_terminal_peer(&publication, &fixture.manager, context));
    assert!(
        native_union(&native, &projects, &agents, &peer)
            .await
            .is_none()
    );
    fs::remove_dir(&fixture.cwd).unwrap();
    fs::rename(&parked, &fixture.cwd).unwrap();
    assert!(peer.matches_current_terminal_peer(&publication, &fixture.manager, context));

    fs::write(native.stop_file("original"), "").unwrap();
    wait_for(&fixture.marker("original"), "ran\n");
    assert!(!peer.matches_current_terminal_peer(&publication, &fixture.manager, context));
    assert!(fixture.manager.is_current_managed_command(&witness));
    assert_eq!(fixture.lifecycle.status().work[0].id, work_id);
    // Same literal CLI command typed in the same persistent shell, not a
    // new generated prepared admission. A fresh actual request gets the
    // old publication candidate, but cannot match or remint its root.
    fs::remove_file(native.stop_file("original")).unwrap();
    fixture
        .manager
        .write(
            &session.pty_id,
            &agent_initial_shell_input(&spawn.command.program, &spawn.command.args),
        )
        .unwrap();
    let later = accept(&mut listener).await;
    assert_eq!(later.terminal_publications().unwrap().len(), 1);
    assert!(publication.same_publication(&publication_for(&later, work_id)));
    assert!(!later.matches_current_terminal_peer(&publication, &fixture.manager, context));
    assert!(
        native_union(&native, &projects, &agents, &later)
            .await
            .is_none()
    );
    assert!(!peer.matches_current_terminal_peer(&publication, &fixture.manager, context));
    fs::write(native.stop_file("original"), "").unwrap();
    wait_for(&fixture.marker("original"), "ran\nran\n");
    fixture.manager.kill(&session.pty_id).unwrap();
    assert!(fixture.lifecycle.status().work.is_empty());
    assert!(!fixture.lifecycle.matches_terminal_publication(&publication));
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn actual_terminal_publication_source_loss_between_sample_and_commit() {
    if !in_clean_fixture_shell(
        "host_binding::actual_terminal_publication_source_loss_between_sample_and_commit",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new_for(Placement::Standalone);
    let mut listener = prepared_listener(&native).await;
    let fixture = &native.fixture;
    let root = &fixture.project.root;
    let projects = Arc::new(ProjectRuntime::default());
    let _preparation = projects
        .preparation_claim(root, fixture.owner.claim_project(root).unwrap())
        .unwrap();
    let spawn = native.spawn_direct("source-loss");
    let session = hosted_pty(&native, &projects, &spawn);
    let (sampled, release, start) =
        pause_at_capture(&native, projects.clone(), session.clone(), spawn);
    sampled.recv_timeout(Duration::from_secs(5)).unwrap();
    let peer = accept(&mut listener).await;
    assert!(peer.terminal_publications().unwrap().is_empty());
    let other = fixture._temp.path().join("lost source");
    fs::create_dir_all(other.join(".svode")).unwrap();
    fs::write(other.join(".svode/config.json"), r#"{"name":"Other"}"#).unwrap();
    retarget_project(&native, &other);
    release.send(()).unwrap();
    start.join().unwrap().unwrap();
    // A successful ordinary literal CLI launch is not proof of Work
    // source publication; restoring the path cannot mint it later.
    retarget_project(&native, root);
    let _foreign_socket = tokio::net::UnixStream::connect(&native.endpoint)
        .await
        .unwrap();
    let later = accept(&mut listener).await;
    assert!(later.terminal_publications().unwrap().is_empty());
    assert_eq!(fixture.lifecycle.status().work.len(), 1);
    assert!(
        peer.native_peer(fixture.host.identity().instance_id)
            .is_some()
    );
    drop(peer);
    wait_for(&fixture.marker("source-loss"), "ran\n");
    fixture.manager.kill(&session.pty_id).unwrap();
    assert!(fixture.lifecycle.status().work.is_empty());
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn actual_terminal_publication_pending_input_or_attach_never_publishes() {
    if !in_clean_fixture_shell(
        "host_binding::actual_terminal_publication_pending_input_or_attach_never_publishes",
        true,
    ) {
        return;
    }
    let native = NativeFixture::new_for(Placement::Standalone);
    let mut listener = prepared_listener(&native).await;
    let fixture = &native.fixture;
    let root = &fixture.project.root;
    let projects = Arc::new(ProjectRuntime::default());
    let _preparation = projects
        .preparation_claim(root, fixture.owner.claim_project(root).unwrap())
        .unwrap();
    let context = prepared_host(&native, &projects);
    for attach in [false, true] {
        let name = if attach {
            "pending-attach"
        } else {
            "pending-input"
        };
        let spawn = native.spawn_direct(name);
        let session = hosted_pty(&native, &projects, &spawn);
        let manager = fixture.manager.clone();
        let host = fixture.host.clone();
        let owner = fixture.owner.clone();
        let lifecycle = fixture.lifecycle.clone();
        let retained_projects = projects.clone();
        let owner_session = session.clone();
        let (publish, get_witness) = mpsc::sync_channel(1);
        let start = thread::spawn(move || {
            let accepted_host =
                PreparedTerminalHost::new(&host, &owner, &retained_projects, &lifecycle);
            manager.start_agent_command_observed_with_host(
                owner_session,
                spawn,
                accepted_host,
                |witness| {
                    publish.send(witness).unwrap();
                    Ok(())
                },
            )
        });
        let witness = get_witness.recv_timeout(Duration::from_secs(3)).unwrap();
        {
            let sessions = fixture.manager.sessions.lock().unwrap();
            let prepared = sessions[&session.pty_id].generated_resume.as_ref().unwrap();
            assert!(
                prepared
                    .native_capture
                    .as_ref()
                    .is_some_and(|capture| capture.is_pending())
            );
        }
        let _foreign_socket = tokio::net::UnixStream::connect(&native.endpoint)
            .await
            .unwrap();
        let early = accept(&mut listener).await;
        assert!(early.terminal_publications().unwrap().is_empty());

        if attach {
            let view = fixture
                .manager
                .attach_panel(
                    &fixture.project,
                    &session.pty_id,
                    TerminalClient {
                        connection: "competing-view".into(),
                        device: Uuid::new_v4(),
                        name: "fixture".into(),
                    },
                    0,
                    true,
                )
                .unwrap();
            drop(view);
        } else {
            fixture.manager.write(&session.pty_id, ":\n").unwrap();
        }
        fs::write(std::env::var_os(SHELL_RELEASE).unwrap(), "").unwrap();
        start.join().unwrap().unwrap();
        // The actual literal command still runs, but cancellation of its
        // pending capture cannot turn its native caller into a publication.
        let peer = accept(&mut listener).await;
        assert!(peer.terminal_publications().unwrap().is_empty());
        assert!(fixture.manager.is_current_managed_command(&witness));
        assert!(!has_host_peer(&native, context, &witness, &peer));
        assert_eq!(fixture.lifecycle.status().work.len(), 1);
        drop(peer);
        wait_for(&fixture.marker(name), "ran\n");
        fixture.manager.kill(&session.pty_id).unwrap();
        assert!(fixture.lifecycle.status().work.is_empty());
    }
}
