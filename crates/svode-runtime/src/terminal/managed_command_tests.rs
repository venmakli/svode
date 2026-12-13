use super::*;
use crate::channel::RequestAddress;
use crate::identity::RuntimeHost;
use crate::lifecycle::{
    BootStart, Guarantees, HostCondition, Lifecycle, LoginSurvival, OwnerAction, RuntimeMode,
    Supervisor, Work,
};
use crate::local::LocalOwner;
use std::fs;

struct Fixture {
    _temp: tempfile::TempDir,
    manager: TerminalManager,
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    lifecycle: Lifecycle,
    project: TerminalProject,
    cwd: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_temp(tempfile::tempdir().unwrap())
    }

    fn with_temp(temp: tempfile::TempDir) -> Self {
        let config = temp.path().join("config");
        let root = temp.path().join("project");
        let space = root.join("Space");
        let cwd = space.join("working directory");
        fs::create_dir_all(root.join(".svode")).unwrap();
        fs::write(
            root.join(".svode/config.json"),
            r#"{"name":"Project","spaces":[{"id":"child","path":"Space"}]}"#,
        )
        .unwrap();
        fs::create_dir_all(space.join(".svode")).unwrap();
        fs::write(space.join(".svode/config.json"), r#"{"name":"Space"}"#).unwrap();
        fs::create_dir(&cwd).unwrap();
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        svode_core::project::registry::add(&config, "project", root.to_str().unwrap()).unwrap();
        let project = TerminalProject::resolve(
            &config,
            host.identity().machine.id,
            host.identity().instance_id,
            root.to_str().unwrap(),
        )
        .unwrap();
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let lifecycle = Lifecycle::new(
            host.identity().instance_id,
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Foreground,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::ForegroundProcess,
                action: OwnerAction::ConnectExplicitly,
            },
        );
        Self {
            _temp: temp,
            manager: TerminalManager::new(WriterRegistry::default()),
            host,
            owner,
            lifecycle,
            project,
            cwd: cwd.canonicalize().unwrap(),
        }
    }

    fn marker(&self, name: &str) -> PathBuf {
        self._temp.path().join(format!("marker {name}"))
    }

    fn spawn_request(&self, name: &str) -> AgentTerminalSpawn {
        let cwd = system_path::user_facing_path(&self.cwd);
        AgentTerminalSpawn {
            agent_session_id: format!("codex:row-{name}"),
            title: Some(name.to_string()),
            source: AgentAdapterKind::Codex.id(),
            source_session_id: format!("row-{name}"),
            resume_session_id: format!("native-{name}"),
            // A harmless native program, distinct arguments with spaces,
            // and append-only output so a duplicate generated write is visible.
            command: AgentSessionResumeCommand {
                display: "native fixture".into(),
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "printf '%s\n' ran >> \"$1\"; pwd > \"$2\"".into(),
                    "fixture".into(),
                    system_path::user_facing_path(&self.marker(name)),
                    system_path::user_facing_path(&self.marker(&format!("cwd {name}"))),
                ],
                cwd: Some(cwd.clone()),
            },
            cwd,
            mcp_project_path: Some(system_path::user_facing_path(&self.project.root)),
        }
    }

    fn claim(&self, spawn: &AgentTerminalSpawn, writer: Writer) -> WriterClaim {
        self.manager
            .writers()
            .claim(
                &native_writer_key(&spawn.source, &spawn.resume_session_id),
                writer,
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
            )
            .unwrap()
    }

    fn work(&self) -> WorkLease {
        self.lifecycle
            .admit(Work::Operation {
                operation: "terminal".into(),
                address: RequestAddress::Project {
                    project: self.project.address.clone(),
                },
            })
            .unwrap()
    }

    fn spawn(&self, spawn: &AgentTerminalSpawn, writer: WriterClaim) -> TerminalSession {
        self.manager
            .spawn_agent_shell_session(
                TerminalHost::default(),
                self.project.clone(),
                spawn,
                writer,
                Some(TerminalProjectHold::Embedded(Arc::new(
                    self.owner.claim_project(&self.project.root).unwrap(),
                ))),
                Some(self.work()),
            )
            .unwrap()
    }

    fn attempt(&self, name: &str) -> (TerminalSession, AgentTerminalSpawn) {
        let spawn = self.spawn_request(name);
        let session = self.spawn(&spawn, self.claim(&spawn, Writer::Pty));
        (session, spawn)
    }

    fn observed(
        &self,
        session: TerminalSession,
        spawn: AgentTerminalSpawn,
    ) -> ManagedTerminalCommandWitness {
        let mut witness = None;
        self.manager
            .start_agent_command_observed(session, spawn, |accepted| {
                witness = Some(accepted);
                Ok(())
            })
            .unwrap();
        witness.unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.manager.kill_all();
    }
}

fn wait_for(path: &Path, expected: &str) {
    let expiry = Instant::now() + Duration::from_secs(8);
    loop {
        if fs::read_to_string(path).is_ok_and(|value| value == expected) {
            return;
        }
        assert!(Instant::now() < expiry, "fixture did not reach {path:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn generated_command_native_exact_one_pre_delivery_callback_and_weak_owner() {
    let fixture = Fixture::new();
    let (session, spawn) = fixture.attempt("current");
    let work = fixture.lifecycle.status().work;
    assert_eq!(work.len(), 1);
    let competing = TerminalManager::new(fixture.manager.writers().clone());
    let mut accepted = None;
    let marker = fixture.marker("current");
    fixture
        .manager
        .start_agent_command_observed(session.clone(), spawn.clone(), |witness| {
            // The actual native command has not executed before admission.
            assert!(!marker.exists());
            assert!(accepted.is_none());
            assert_eq!(witness.pty_id(), session.pty_id);
            let facts = witness.facts().unwrap();
            assert_eq!(facts.project, fixture.project.address);
            assert_eq!(facts.runtime_instance, fixture.host.identity().instance_id);
            assert_eq!(facts.space_id.as_deref(), Some("child"));
            assert_eq!(facts.cwd, system_path::user_facing_path(&fixture.cwd));
            assert_eq!(facts.source, spawn.source);
            assert_eq!(facts.source_session_id, spawn.source_session_id);
            assert_eq!(facts.agent_session_id, spawn.agent_session_id);
            assert_eq!(
                facts.writer_target,
                WriterTarget::Session(native_writer_key(&spawn.source, &spawn.resume_session_id))
            );
            assert_eq!(facts.program, spawn.command.program);
            assert_eq!(facts.args, spawn.command.args);
            assert_eq!(fixture.lifecycle.status().work, work);
            accepted = Some(witness);
            Ok(())
        })
        .unwrap();
    let witness = accepted.unwrap();
    wait_for(&marker, "ran\n");
    wait_for(
        &fixture.marker("cwd current"),
        &format!("{}\n", system_path::user_facing_path(&fixture.cwd)),
    );
    assert!(fixture.manager.is_current_managed_command(&witness));
    assert!(fixture.manager.clone().is_current_managed_command(&witness));
    assert!(!competing.is_current_managed_command(&witness));
    assert_eq!(fixture.lifecycle.status().work, work);

    // A duplicate prepared start cannot enqueue another generated command.
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session.clone(), spawn.clone(), |_| {
                panic!("duplicate start must not call the observer")
            })
            .is_err()
    );
    // Deliver ordinary input behind the same writer queue; the marker
    // sequence proves there was one actual generated command rather than two.
    let barrier = fixture.marker("barrier");
    fixture
        .manager
        .write(
            &session.pty_id,
            &agent_initial_shell_input(
                "/bin/sh",
                &[
                    "-c".into(),
                    "printf 'barrier' > \"$1\"".into(),
                    "fixture".into(),
                    barrier.to_string_lossy().into_owned(),
                ],
            ),
        )
        .unwrap();
    wait_for(&barrier, "barrier");
    assert_eq!(fs::read_to_string(marker).unwrap(), "ran\n");

    // Client view detach/re-entry neither starts work nor renews the witness.
    let view = fixture
        .manager
        .attach_panel(
            &fixture.project,
            &session.pty_id,
            TerminalClient {
                connection: "first-view".into(),
                device: Uuid::new_v4(),
                name: "fixture".into(),
            },
            0,
            true,
        )
        .unwrap();
    drop(view);
    assert!(fixture.manager.is_current_managed_command(&witness));

    // An actual relink changes the writer generation and permanently retires
    // the admitted observation, even if the PTY later follows the old row.
    let linked = CurrentPtySession {
        pty_id: session.pty_id.clone(),
        agent_session_id: "codex:other".into(),
        source: spawn.source.clone(),
        source_session_id: "other".into(),
        approximate: false,
    };
    fixture.manager.follow_current_sessions(&[linked]).unwrap();
    fixture
        .manager
        .follow_current_sessions(&[CurrentPtySession {
            pty_id: session.pty_id.clone(),
            agent_session_id: spawn.agent_session_id,
            source: spawn.source,
            source_session_id: spawn.source_session_id,
            approximate: false,
        }])
        .unwrap();
    assert!(!fixture.manager.is_current_managed_command(&witness));
    assert!(witness.facts().is_none());
    fixture.manager.kill(&session.pty_id).unwrap();
    assert!(fixture.lifecycle.status().work.is_empty());
}

#[test]
fn generated_command_native_refuses_unselected_or_reattached_shells() {
    // The ordinary input below is for a live shell. Login scripts may
    // otherwise consume it before that shell accepts interactive input.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let case = "generated_command_native_refuses_unselected_or_reattached_shells";
        let module = module_path!().split_once("::").unwrap().1;
        if !native::in_clean_fixture_shell_for(case, &format!("{module}::{case}"), false) {
            return;
        }
    }
    let fixture = Fixture::new();
    let spawn = fixture.spawn_request("generic");
    let panel = fixture
        .manager
        .spawn_panel(
            TerminalHost::default(),
            fixture.project.clone(),
            system_path::user_facing_path(&fixture.project.root),
            80,
            24,
            None,
            None,
        )
        .unwrap();
    let session = panel.session;
    fixture
        .manager
        .register_existing_agent_session(
            session.pty_id.clone(),
            spawn.agent_session_id.clone(),
            None,
            spawn.source.clone(),
            spawn.resume_session_id.clone(),
            None,
            None,
        )
        .unwrap();
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session.clone(), spawn, |_| {
                panic!("existing row/writer is not generated admission")
            })
            .is_err()
    );
    // Ordinary input still reaches the generic shell without minting any
    // generated producer.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    wait_for(
        Path::new(&std::env::var_os(native::SHELL_READY).unwrap()),
        "ready",
    );
    let marker = fixture.marker("generic-ordinary");
    fixture
        .manager
        .write(
            &session.pty_id,
            &agent_initial_shell_input(
                "/bin/sh",
                &[
                    "-c".into(),
                    "printf 'ordinary' > \"$1\"".into(),
                    "fixture".into(),
                    marker.to_string_lossy().into_owned(),
                ],
            ),
        )
        .unwrap();
    wait_for(&marker, "ordinary");
    fixture.manager.kill(&session.pty_id).unwrap();

    let (session, spawn) = fixture.attempt("attached");
    let view = fixture
        .manager
        .attach_panel(
            &fixture.project,
            &session.pty_id,
            TerminalClient {
                connection: "early-view".into(),
                device: Uuid::new_v4(),
                name: "fixture".into(),
            },
            0,
            true,
        )
        .unwrap();
    drop(view);
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |_| {
                panic!("reattached shell is not an unprompted generated command")
            })
            .is_err()
    );

    let (session, spawn) = fixture.attempt("raw");
    fixture.manager.write(&session.pty_id, ":\n").unwrap();
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |_| {
                panic!("user input cannot become prepared generated admission")
            })
            .is_err()
    );
    assert!(!fixture.marker("attached").exists());
    assert!(!fixture.marker("raw").exists());

    let (session, spawn) = fixture.attempt("ordinary");
    fixture
        .manager
        .start_agent_command(session.clone(), spawn.clone())
        .unwrap();
    wait_for(&fixture.marker("ordinary"), "ran\n");
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |_| {
                panic!("ordinary delivered command cannot be upgraded afterward")
            })
            .is_err()
    );
}

#[test]
fn generated_command_native_refuses_changed_command_source_and_writer() {
    let fixture = Fixture::new();
    let (session, mut spawn) = fixture.attempt("wrong-command");
    spawn.command.args.push("unexpected".into());
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |_| { panic!("replaced command") })
            .is_err()
    );

    let (session, mut spawn) = fixture.attempt("wrong-source");
    spawn.source_session_id = "other-row".into();
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |_| { panic!("replaced source") })
            .is_err()
    );

    let spawn = fixture.spawn_request("wrong-writer-kind");
    let session = fixture.spawn(&spawn, fixture.claim(&spawn, Writer::Acp));
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |_| {
                panic!("not a managed PTY writer")
            })
            .is_err()
    );

    let spawn = fixture.spawn_request("wrong-writer-target");
    let wrong = fixture.spawn_request("other-native");
    let session = fixture.spawn(&spawn, fixture.claim(&wrong, Writer::Pty));
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |_| { panic!("wrong native target") })
            .is_err()
    );

    let (session, spawn) = fixture.attempt("replaced-writer");
    // Same target, but a new live claim generation is not the original.
    fixture
        .manager
        .writer_claims
        .lock()
        .unwrap()
        .remove(&session.pty_id);
    let replacement = fixture.claim(&spawn, Writer::Pty);
    fixture
        .manager
        .writer_claims
        .lock()
        .unwrap()
        .insert(session.pty_id.clone(), replacement);
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |_| { panic!("writer replacement") })
            .is_err()
    );

    let (session, spawn) = fixture.attempt("retired");
    fixture.manager.kill(&session.pty_id).unwrap();
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |_| { panic!("retired PTY") })
            .is_err()
    );
    for name in [
        "wrong-command",
        "wrong-source",
        "wrong-writer-kind",
        "wrong-writer-target",
        "replaced-writer",
        "retired",
    ] {
        assert!(!fixture.marker(name).exists());
    }
}

#[test]
fn generated_command_native_revokes_refusal_failed_delivery_and_settlement() {
    let fixture = Fixture::new();
    let (session, spawn) = fixture.attempt("refused");
    let mut witness = None;
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |accepted| {
                witness = Some(accepted);
                Err(refused())
            })
            .is_err()
    );
    let witness = witness.unwrap();
    assert!(witness.facts().is_none());
    assert!(!fixture.manager.is_current_managed_command(&witness));
    assert!(!fixture.marker("refused").exists());

    let (session, spawn) = fixture.attempt("closed-before-delivery");
    let input_open = fixture.manager.sessions.lock().unwrap()[&session.pty_id]
        .input
        .open
        .clone();
    let mut witness = None;
    // Actual TerminalInput's existing close fence, applied immediately
    // after pre-queue acceptance so the native writer refuses delivery.
    assert!(
        fixture
            .manager
            .start_agent_command_observed(session, spawn, |accepted| {
                witness = Some(accepted);
                input_open.store(false, Ordering::Release);
                Ok(())
            })
            .is_err()
    );
    let witness = witness.unwrap();
    assert!(witness.facts().is_none());
    assert!(!fixture.manager.is_current_managed_command(&witness));
    assert!(!fixture.marker("closed-before-delivery").exists());

    let (session, spawn) = fixture.attempt("known-settlement");
    let witness = fixture.observed(session.clone(), spawn);
    wait_for(&fixture.marker("known-settlement"), "ran\n");
    assert!(fixture.manager.is_current_managed_command(&witness));
    // The existing settling owner revokes the generation even when its
    // native shell remains, without claiming a command child lifetime.
    fixture.manager.finish_surface(
        &session.pty_id,
        SessionState::Idle { stop_reason: None },
        Some(0),
        "known fixture settlement",
    );
    assert!(!fixture.manager.is_current_managed_command(&witness));
    assert!(witness.facts().is_none());
    assert!(
        fixture
            .manager
            .sessions
            .lock()
            .unwrap()
            .contains_key(&session.pty_id)
    );

    let (session, spawn) = fixture.attempt("owner-exit");
    let witness = fixture.observed(session.clone(), spawn);
    wait_for(&fixture.marker("owner-exit"), "ran\n");
    fixture.manager.kill(&session.pty_id).unwrap();
    assert!(!fixture.manager.is_current_managed_command(&witness));
    assert!(witness.facts().is_none());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "managed_command_native_tests.rs"]
pub(in crate::terminal) mod native;
