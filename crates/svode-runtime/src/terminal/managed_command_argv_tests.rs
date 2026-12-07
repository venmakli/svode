use super::host_binding::{has_host_peer, prepared_host, prepared_start};
use super::*;
use crate::project_runtime::ProjectRuntime;
use svode_core::process::native_sources::{
    NativeExecutableSource, NativeProcessObservation, NativeWorkingDirectory,
    observe_same_account_process,
};

fn job_with_peer(
    native: &NativeFixture,
    session: &TerminalSession,
    accepted: &AcceptedAgent,
) -> NativeProcessObservation {
    let sessions = native.fixture.manager.sessions.lock().unwrap();
    let process = &sessions[&session.pty_id];
    let shell =
        observe_same_account_process(process.child.process_id().unwrap() as libc::pid_t).unwrap();
    let group = process
        .master
        .as_ref()
        .unwrap()
        .process_group_leader()
        .unwrap();
    let job = observe_same_account_process(group).unwrap();
    assert!(job.is_direct_child_of(&shell));
    assert_eq!(job.process_group(), group);
    assert!(
        NativeExecutableSource::observe(&native.executable)
            .unwrap()
            .matches_loaded(&job)
    );
    let peer = accepted
        .native_peer(native.fixture.host.identity().instance_id)
        .unwrap();
    assert!(peer.has_current_ancestor(&job));
    job
}

/// This only changes the clean test subprocess's temporary profile, never
/// an actual provider or the working user's shell config.
fn prepend_fixture_profile(script: &str) {
    assert!(
        std::env::var(FIXTURE_CASE)
            .unwrap()
            .starts_with("argv_binding::")
    );
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let profile = home.join(".bash_profile");
    let original = fs::read_to_string(&profile).unwrap();
    fs::write(profile, format!("{script}\n{original}")).unwrap();
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_direct_argv_exact_literal_and_later_native_cwd_change_preserve_host_source() {
    if !in_clean_fixture_shell(
        "argv_binding::native_direct_argv_exact_literal_and_later_native_cwd_change_preserve_host_source",
        false,
    ) {
        return;
    }
    let mut native = NativeFixture::new_for(Placement::Standalone);
    // The selected executable pathname itself has spaces and non-ASCII,
    // in addition to the literal args and physical cwd.
    let renamed = native.executable.with_file_name("direct Своде agent");
    fs::rename(&native.executable, &renamed).unwrap();
    native.executable = renamed;
    let mut listener = native.listen().await;
    let root = &native.fixture.project.root;
    let projects = ProjectRuntime::default();
    let _preparation = projects
        .preparation_claim(root, native.fixture.owner.claim_project(root).unwrap())
        .unwrap();
    let host = prepared_host(&native, &projects);
    let mut spawn = native.spawn_direct("exact-argv");
    let other_cwd = native.fixture._temp.path().join("other physical cwd");
    fs::create_dir(&other_cwd).unwrap();
    let other_cwd = other_cwd.canonicalize().unwrap();
    let trigger = native.fixture.marker("cwd-trigger");
    let changed = native.fixture.marker("cwd-transition");
    spawn.command.args.extend([
        "change-cwd-fixture".into(),
        trigger.to_str().unwrap().into(),
        other_cwd.to_str().unwrap().into(),
        changed.to_str().unwrap().into(),
        "two words".into(),
        "Своде 日本語".into(),
        "quote's intact".into(),
        String::new(),
    ]);
    let session = native.pty_with_hold(
        &spawn,
        TerminalHost::default(),
        Some(TerminalProjectHold::Standalone(
            projects.hold_project(root).unwrap(),
        )),
        Some(native.fixture.work()),
    );
    let witness = prepared_start(&native, host, session.clone(), spawn.clone());
    let peer = accept(&mut listener).await;
    assert!(has_host_peer(&native, host, &witness, &peer));
    let job = job_with_peer(&native, &session, &peer);
    let source = NativeExecutableSource::observe(&native.executable).unwrap();
    let initial = NativeWorkingDirectory::observe(&native.fixture.cwd).unwrap();
    let other = NativeWorkingDirectory::observe(&other_cwd).unwrap();
    assert!(source.matches_initial_invocation(&job, &spawn.command.args, &initial));
    assert!(!source.matches_initial_invocation(&job, &spawn.command.args, &other));

    // The original synthetic command may actually change its cwd after
    // capture. It still owns the same exact argv and initial host Work.
    fs::write(trigger, "").unwrap();
    wait_for(&changed, "changed");
    assert!(source.matches_initial_invocation(&job, &spawn.command.args, &other));
    assert!(!source.matches_initial_invocation(&job, &spawn.command.args, &initial));
    assert!(has_host_peer(&native, host, &witness, &peer));
    drop(peer);
    wait_for(&native.fixture.marker("exact-argv"), "ran\n");
    native.fixture.manager.kill(&session.pty_id).unwrap();
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_direct_argv_wrong_initial_arguments_same_image_refuse() {
    if !in_clean_fixture_shell(
        "argv_binding::native_direct_argv_wrong_initial_arguments_same_image_refuse",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new();
    let mut listener = native.listen().await;
    // A clean fixture shell invokes the same synthetic absolute image
    // with one intentional wrong argument. This is not launch behavior
    // added to Svode or a matcher for arbitrary shell functions.
    let program = native.executable.to_str().unwrap();
    prepend_fixture_profile(&format!(
        "function {program}() {{ command {} \"$@\" 'wrong fixture arg'; }}",
        shell_quote_arg(program),
    ));
    let spawn = native.spawn_direct("wrong-argv");
    let session = native.pty(&spawn);
    let witness = native.fixture.observed(session.clone(), spawn.clone());
    let peer = accept(&mut listener).await;
    let job = job_with_peer(&native, &session, &peer);
    let source = NativeExecutableSource::observe(&native.executable).unwrap();
    let dir = NativeWorkingDirectory::observe(&native.fixture.cwd).unwrap();
    let mut actual = spawn.command.args.clone();
    actual.push("wrong fixture arg".into());
    assert!(source.matches_initial_invocation(&job, &actual, &dir));
    assert!(!source.matches_current_argv(&job, &spawn.command.args));
    assert!(!native.has_peer(&witness, &peer));
    drop(peer);
    wait_for(&native.fixture.marker("wrong-argv"), "ran\n");
    native.fixture.manager.kill(&session.pty_id).unwrap();
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_direct_argv_wrong_initial_cwd_same_image_refuses() {
    if !in_clean_fixture_shell(
        "argv_binding::native_direct_argv_wrong_initial_cwd_same_image_refuses",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new();
    let mut listener = native.listen().await;
    let wrong_cwd = native.fixture._temp.path().join("unexpected cwd");
    fs::create_dir(&wrong_cwd).unwrap();
    let wrong_cwd = wrong_cwd.canonicalize().unwrap();
    prepend_fixture_profile(&format!(
        "cd -- {}",
        shell_quote_arg(wrong_cwd.to_str().unwrap())
    ));
    let spawn = native.spawn_direct("wrong-cwd");
    let session = native.pty(&spawn);
    let witness = native.fixture.observed(session.clone(), spawn.clone());
    let peer = accept(&mut listener).await;
    let job = job_with_peer(&native, &session, &peer);
    let source = NativeExecutableSource::observe(&native.executable).unwrap();
    let selected = NativeWorkingDirectory::observe(&native.fixture.cwd).unwrap();
    let actual = NativeWorkingDirectory::observe(&wrong_cwd).unwrap();
    assert!(source.matches_initial_invocation(&job, &spawn.command.args, &actual));
    assert!(!source.matches_initial_invocation(&job, &spawn.command.args, &selected));
    assert!(!native.has_peer(&witness, &peer));
    drop(peer);
    wait_for(&native.fixture.marker("wrong-cwd"), "ran\n");
    native.fixture.manager.kill(&session.pty_id).unwrap();
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_direct_argv_self_exec_retires_same_pid_even_after_original_args_restore() {
    if !in_clean_fixture_shell(
        "argv_binding::native_direct_argv_self_exec_retires_same_pid_even_after_original_args_restore",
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
    let host = prepared_host(&native, &projects);
    let mut spawn = native.spawn_direct("same-pid-exec");
    let change = native.fixture.marker("exec-change");
    let restore = native.fixture.marker("exec-restore");
    let transition = native.fixture.marker("exec-transition");
    spawn.command.args.extend([
        "self-exec-original".into(),
        change.to_str().unwrap().into(),
        restore.to_str().unwrap().into(),
        transition.to_str().unwrap().into(),
    ]);
    let session = native.pty_with_hold(
        &spawn,
        TerminalHost::default(),
        Some(TerminalProjectHold::Standalone(
            projects.hold_project(root).unwrap(),
        )),
        Some(native.fixture.work()),
    );
    let witness = prepared_start(&native, host, session.clone(), spawn.clone());
    let peer = accept(&mut listener).await;
    assert!(has_host_peer(&native, host, &witness, &peer));
    let before = job_with_peer(&native, &session, &peer);
    let source = NativeExecutableSource::observe(&native.executable).unwrap();

    fs::write(change, "").unwrap();
    wait_for(&transition, "altered");
    // Same real process incarnation and connected descendant, same
    // physical native image, but different argv following the benign exec.
    let changed = job_with_peer(&native, &session, &peer);
    assert!(changed == before);
    assert!(!source.matches_current_argv(&changed, &spawn.command.args));
    let mut altered_args = spawn.command.args.clone();
    altered_args[3] = "self-exec-mutated".into();
    assert!(source.matches_current_argv(&changed, &altered_args));
    assert!(!has_host_peer(&native, host, &witness, &peer));

    // Even observing the original argv again cannot re-create a capture
    // whose exact native generation/argv evidence has been retired.
    fs::write(restore, "").unwrap();
    wait_for(&transition, "restored");
    let restored = job_with_peer(&native, &session, &peer);
    assert!(restored == before);
    assert!(source.matches_current_argv(&restored, &spawn.command.args));
    assert!(!native.has_peer(&witness, &peer));
    assert!(!has_host_peer(&native, host, &witness, &peer));
    drop(peer);
    wait_for(&native.fixture.marker("same-pid-exec"), "ran\n");
    native.fixture.manager.kill(&session.pty_id).unwrap();
}
