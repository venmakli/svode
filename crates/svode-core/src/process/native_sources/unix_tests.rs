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
    assert!(matches!(
        observe_known_live_sources(&current, std::slice::from_ref(&active)),
        Ok(_) | Err(NativeSourceProcessError::GenerationUnverified)
    ));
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
