use super::*;
use std::io::Read;
use std::process::{Child, Command, Stdio};

struct FixtureChild(Child);

impl FixtureChild {
    fn spawn(path: &Path, marker: u8) -> Self {
        let mut child = Self(
            Command::new(path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut found = [0u8; 1];
        child
            .0
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut found)
            .unwrap();
        assert_eq!(found, [marker]);
        child
    }

    fn pid(&self) -> libc::pid_t {
        self.0.id() as libc::pid_t
    }

    fn still_live(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for FixtureChild {
    fn drop(&mut self) {
        // The fixture exits normally when its own controller closes stdin.
        // No process signal, including on failure of the observation.
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

fn make_fixture(source: &Path, executable: &Path, marker: u8) {
    let generation = format!("-DGEN={marker}");
    #[cfg(target_os = "macos")]
    let compiler = "/usr/bin/clang";
    #[cfg(target_os = "linux")]
    let compiler = "/usr/bin/cc";
    assert!(
        Command::new(compiler)
            .args(["-O2", &generation])
            .arg(source)
            .arg("-o")
            .arg(executable)
            .status()
            .unwrap()
            .success()
    );
    #[cfg(target_os = "macos")]
    assert!(
        Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--timestamp=none",
                "--identifier",
                "app.svode.qa.native-source"
            ])
            .arg(executable)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn peer_exit_rejects_incomplete_observations_and_reused_process_generations() {
    let pid = std::process::id() as libc::pid_t;
    let Presence::Present(observed) = platform::process(pid) else {
        panic!("self observation");
    };
    assert!(!confirmed_exit(&observed, Presence::Present(observed)));
    assert!(!confirmed_exit(&observed, Presence::Unknown));
    // Missing process information alone cannot hide a live PID.
    assert!(!confirmed_exit(&observed, Presence::Gone));
    let mut exited = observed;
    exited.generation.dead = true;
    assert!(confirmed_exit(&observed, Presence::Present(exited)));
    let mut reused = exited;
    reused.generation.start.0 += 1;
    assert!(!confirmed_exit(&observed, Presence::Present(reused)));
    let mut changed = exited;
    changed.generation.uid ^= 1;
    assert!(!confirmed_exit(&observed, Presence::Present(changed)));
    let mut reparented = exited;
    reparented.parent ^= 1;
    assert!(!confirmed_exit(&observed, Presence::Present(reparented)));
}

#[test]
fn current_native_source_is_the_actual_loaded_generation() {
    let current = observe_current_native_source().unwrap();
    assert_eq!(
        current.path(),
        std::env::current_exe().unwrap().canonicalize().unwrap()
    );
    assert_eq!(observe_current_native_source().unwrap(), current);
}

#[test]
fn native_source_scope_refuses_nonabsolute_or_parent_paths() {
    assert_eq!(
        observe_known_live_sources(Path::new("relative"), &[]),
        Err(NativeSourceProcessError::UnverifiedScope)
    );
    assert_eq!(
        observe_known_live_sources(Path::new("/tmp/../other"), &[]),
        Err(NativeSourceProcessError::UnverifiedScope)
    );
}

#[test]
#[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
fn native_source_observer_distinguishes_same_path_generations_and_keeps_children_live() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("child.c");
    std::fs::write(
        &source,
        b"#include <stdio.h>\nint main(void) { if (fputc(GEN, stdout) == EOF || fflush(stdout) != 0) return 1; while (fgetc(stdin) != EOF) {} return 0; }\n",
    ).unwrap();
    let active = root.join("active");
    let candidate = root.join("candidate");
    let unrelated_path = root.join("unrelated");
    make_fixture(&source, &active, b'A');
    make_fixture(&source, &candidate, b'B');
    make_fixture(&source, &unrelated_path, b'C');

    // SAFETY: actual current account and PID, no supplied process target.
    let (self_pid, uid) = unsafe { (libc::getpid(), libc::geteuid()) };
    let current = std::env::current_exe().unwrap().canonicalize().unwrap();
    let own_origin = FileIdentity::read(&current).unwrap();
    verify_current(self_pid, uid, &current, &own_origin)
        .expect("current image must match its own source");

    let locations = HashSet::from([active.as_path()]);
    let mut old = FixtureChild::spawn(&active, b'A');
    let before = match probe(old.pid(), uid, &locations) {
        Occupant::Relevant {
            generation,
            image: ImageMatch::Current,
        } => generation,
        observed => panic!("expected current fixture generation: {observed:?}"),
    };
    let old_file = FileIdentity::read(&active).unwrap();
    std::fs::rename(&candidate, &active).unwrap();
    let new_file = FileIdentity::read(&active).unwrap();
    assert_ne!(old_file, new_file);
    assert_eq!(
        probe(old.pid(), uid, &locations),
        Occupant::Relevant {
            generation: before,
            image: ImageMatch::Stale
        }
    );

    let mut new = FixtureChild::spawn(&active, b'B');
    let after = verify_current(new.pid(), uid, &active, &new_file).unwrap();
    assert_ne!(before, after);
    assert_eq!(
        verify_current(old.pid(), uid, &active, &new_file),
        Err(NativeSourceProcessError::CurrentImageUnverified)
    );
    assert_eq!(
        observe_known_live_sources(&active, &[]),
        Err(NativeSourceProcessError::CurrentImageUnverified)
    );
    let mut unrelated = FixtureChild::spawn(&unrelated_path, b'C');
    assert_eq!(
        probe(unrelated.pid(), uid, &locations),
        Occupant::AbsentOrUnrelated
    );
    assert_eq!(
        observe_known_live_sources(&current, std::slice::from_ref(&active)),
        Err(NativeSourceProcessError::KnownLiveSource)
    );
    assert!(old.still_live());
    assert!(new.still_live());
    assert!(unrelated.still_live());
    drop(old);
    drop(new);
    // A different live harmless process is still outside the exact scope.
    // Other unclassifiable own-account processes may conservatively refuse
    // this sampled negative observation; no assertion of global absence.
    match observe_known_live_sources(&current, std::slice::from_ref(&active)) {
        Ok(_) | Err(NativeSourceProcessError::GenerationUnverified) => {}
        #[cfg(target_os = "linux")]
        Err(NativeSourceProcessError::ExecutableAccessDenied) => {}
        result => panic!("unexpected source observation: {result:?}"),
    }
    assert!(unrelated.still_live());
}

#[test]
#[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
fn native_process_ancestry_and_direct_image_reject_later_generation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let code = root.join("child.c");
    std::fs::write(
        &code,
        b"#include <stdio.h>\nint main(void) { if (fputc(GEN, stdout) == EOF || fflush(stdout) != 0) return 1; while (fgetc(stdin) != EOF) {} return 0; }\n",
    ).unwrap();
    let executable = root.join("direct");
    make_fixture(&code, &executable, b'A');
    let expected = observe_executable_source(&executable).unwrap();
    let wrong = observe_executable_source(&code).unwrap();
    // SAFETY: observe the actual test process and its owned child handle.
    let parent_pid = unsafe { libc::getpid() };
    let parent = observe_same_account_process(parent_pid).unwrap();
    assert!(observe_same_account_process(-1).is_none());
    let child = FixtureChild::spawn(&executable, b'A');
    let first = observe_same_account_process(child.pid()).unwrap();
    assert!(first.is_direct_child_of(&parent));
    assert!(first.has_current_ancestor(&parent));
    assert!(first.has_current_ancestor(&first));
    assert!(!parent.has_current_ancestor(&first));
    assert!(expected.matches_loaded(&first));
    assert!(!wrong.matches_loaded(&first));
    drop(child);
    assert!(!first.is_current());
    assert!(!expected.matches_loaded(&first));

    let other = FixtureChild::spawn(&executable, b'A');
    let later = observe_same_account_process(other.pid()).unwrap();
    assert!(later.is_direct_child_of(&parent));
    assert!(expected.matches_loaded(&later));
    assert!(!later.has_current_ancestor(&first));
    assert!(!first.has_current_ancestor(&parent));
}

#[test]
fn exact_native_argv_expected_bounds_refuse_unrepresentable_commands() {
    assert!(ExpectedArgv::new(b"", &[]).is_none());
    assert!(ExpectedArgv::new(b"/tmp/direct\0other", &[]).is_none());
    assert!(ExpectedArgv::new(b"/tmp/direct", &["arg\0other".into()]).is_none());
    assert!(ExpectedArgv::new(b"/tmp/direct", &[]).is_some());
    let excessive = vec![String::new(); MAX_ARGC];
    assert!(ExpectedArgv::new(b"/tmp/direct", &excessive).is_none());
    assert!(ExpectedArgv::new(b"/tmp/direct", &["a".repeat(MAX_ARGV_BYTES)]).is_none());
}

#[test]
#[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
fn native_process_direct_invocation_matches_exact_args_and_initial_physical_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let code = root.join("child.c");
    std::fs::write(
        &code,
        b"#include <stdio.h>\nint main(void) { if (fputc(GEN, stdout) == EOF || fflush(stdout) != 0) return 1; while (fgetc(stdin) != EOF) {} return 0; }\n",
    ).unwrap();
    let executable = root.join("direct");
    make_fixture(&code, &executable, b'A');
    let cwd = root.join("working folder");
    let unrelated = root.join("other");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&unrelated).unwrap();
    let source = NativeExecutableSource::observe(&executable).unwrap();
    let directory = NativeWorkingDirectory::observe(&cwd).unwrap();
    let wrong = NativeWorkingDirectory::observe(&unrelated).unwrap();
    let args = vec!["two words".to_owned(), "Своде".to_owned(), String::new()];
    let mut child = FixtureChild(
        Command::new(&executable)
            .args(&args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut ready = [0u8; 1];
    child
        .0
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(ready, [b'A']);
    let generation = observe_same_account_process(child.pid()).unwrap();
    assert!(source.matches_initial_invocation(&generation, &args, &directory));
    assert!(source.matches_current_argv(&generation, &args));
    assert!(!source.matches_initial_invocation(&generation, &args, &wrong));
    assert!(!source.matches_current_argv(&generation, &args[..2]));
    let mut wrong_args = args.clone();
    wrong_args[1] = "different".into();
    assert!(!source.matches_current_argv(&generation, &wrong_args));

    // Same cwd spelling after physical replacement is not the initial
    // directory. Re-reading current argv does not require its cwd now.
    let parked = root.join("parked");
    std::fs::rename(&cwd, &parked).unwrap();
    std::fs::create_dir(&cwd).unwrap();
    assert!(!source.matches_initial_invocation(&generation, &args, &directory));
    assert!(source.matches_current_argv(&generation, &args));
    drop(child);
    assert!(!source.matches_current_argv(&generation, &args));
}

#[tokio::test]
#[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
async fn native_owned_root_generation_rejects_foreign_exec_and_exit() {
    // Real native fixtures rather than protected Apple system images
    // (their dynamic code validity is not guaranteed on macOS).
    use crate::process::ProcessTree;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("root.c");
    std::fs::write(
        &source,
        b"#include <stdio.h>\n#include <unistd.h>\nint main(int argc, char **argv) { if (fputc(GEN, stdout) == EOF || fflush(stdout) != 0) return 1; if (argc > 1) { if (fgetc(stdin) == EOF) return 2; execl(argv[1], argv[1], (char *)0); return 3; } while (fgetc(stdin) != EOF) {} return 0; }\n",
    ).unwrap();
    let first = root.join("first");
    let next = root.join("next");
    make_fixture(&source, &first, b'A');
    make_fixture(&source, &next, b'B');

    let mut command = tokio::process::Command::new(&first);
    command
        .arg(&next)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut tree = ProcessTree::spawn(&mut command).unwrap();
    let mut input = tree.child().stdin.take().unwrap();
    let mut output = tree.child().stdout.take().unwrap();
    assert_eq!(output.read_u8().await.unwrap(), b'A');
    let observed = tree.observe_root_generation().unwrap();
    let again = tree.observe_root_generation().unwrap();
    assert!(observed.same_root_generation(&again));
    assert!(tree.is_current_root_generation(&observed));
    assert_eq!(std::sync::Arc::strong_count(&tree.signal), 1);

    let mut command = tokio::process::Command::new(&next);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut foreign = ProcessTree::spawn(&mut command).unwrap();
    assert_eq!(
        foreign
            .child()
            .stdout
            .as_mut()
            .unwrap()
            .read_u8()
            .await
            .unwrap(),
        b'B'
    );
    let foreign_root = foreign.observe_root_generation().unwrap();
    assert!(!foreign_root.same_root_generation(&observed));
    assert!(!foreign.is_current_root_generation(&observed));
    assert!(!tree.is_current_root_generation(&foreign_root));
    foreign.kill().await;
    assert!(foreign_root.tree.upgrade().is_none());

    // The same actual child handle execs a different signed image.
    // A readiness byte from that image confirms exec completed.
    input.write_all(b"x").await.unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), output.read_u8())
            .await
            .unwrap()
            .unwrap(),
        b'B'
    );
    let replacement = tree.observe_root_generation().unwrap();
    assert_eq!(replacement.process.pid(), observed.process.pid());
    assert!(!observed.same_root_generation(&replacement));
    assert!(!tree.is_current_root_generation(&observed));
    assert!(tree.is_current_root_generation(&replacement));

    drop(input);
    tokio::time::timeout(std::time::Duration::from_secs(5), tree.root_exit())
        .await
        .unwrap();
    // An unreaped but exited root is not live native evidence.
    assert!(tree.observe_root_generation().is_none());
    assert!(!tree.is_current_root_generation(&replacement));
    tree.kill().await;
    assert!(observed.tree.upgrade().is_none());
}

#[test]
#[ignore = "requires native Unix compiler and own-account process observation"]
fn native_target_parent_is_exact_and_never_exempts_another_loaded_source() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let code = root.join("parent.c");
    let parent = root.join("parent");
    std::fs::write(
        &code,
        b"#include <stdio.h>\n#include <unistd.h>\n#include <sys/wait.h>\nint main(int n, char **a) { if (n == 1) { if (fputc(GEN, stdout) == EOF || fflush(stdout) != 0) return 1; while (fgetc(stdin) != EOF) {} return 0; } pid_t p=fork(); if (p < 0) return 2; if (!p) { execl(a[1],a[1],\"--exact\",a[2],\"--ignored\",\"--nocapture\",(char *)0); _exit(3); } int status; if (waitpid(p,&status,0) != p || !WIFEXITED(status)) return 4; return WEXITSTATUS(status); }\n",
    ).unwrap();
    make_fixture(&code, &parent, b'P');
    let current = std::env::current_exe().unwrap().canonicalize().unwrap();
    // The observer must be a different physical executable from this
    // outer test process, which remains live during the native scan.
    let child = root.join("child-test");
    std::fs::copy(current, &child).unwrap();
    let run = |case| {
        let output = Command::new(&parent)
            .arg(&child)
            .arg("process::native_sources::native::tests::native_target_parent_child")
            .env("SVODE_NATIVE_PARENT_FIXTURE_CASE", case)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("verified native target parent fixture"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run("exact");
    let mut other = FixtureChild::spawn(&parent, b'P');
    run("conflict");
    assert!(other.still_live());
}

#[test]
#[ignore = "only invoked by the exact native parent fixture"]
fn native_target_parent_child() {
    let Ok(case) = std::env::var("SVODE_NATIVE_PARENT_FIXTURE_CASE") else {
        return; // fixture-only child entry; the parent requires its marker
    };
    // SAFETY: actual native observing child and native parent.
    let (pid, ppid) = unsafe { (libc::getpid(), libc::getppid()) };
    let child = observe_same_account_process(pid).unwrap();
    let parent = observe_same_account_process(ppid).unwrap();
    let source = observe_loaded_executable(&parent).unwrap();
    assert!(child.is_direct_child_of(&parent));
    let current = observe_current_native_source().unwrap();
    let locations = [source.path.clone()];
    assert_eq!(
        observe_known_live_sources(current.path(), &locations),
        Err(NativeSourceProcessError::KnownLiveSource)
    );
    let result =
        observe_known_live_sources_with_target_parent(current.path(), &locations, &parent, &source);
    match case.as_str() {
        "exact" => assert!(result.is_ok(), "{result:?}"),
        "conflict" => assert_eq!(result, Err(NativeSourceProcessError::KnownLiveSource)),
        _ => panic!("unknown test fixture case"),
    }
    // Even a current loaded source cannot exempt the observer itself or
    // another arbitrary generation instead of its actual native parent.
    assert_eq!(
        observe_known_live_sources_with_target_parent(current.path(), &locations, &child, &source,),
        Err(NativeSourceProcessError::GenerationUnverified),
    );
    println!("verified native target parent fixture");
}
