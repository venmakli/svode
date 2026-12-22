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
    let active = root.join("svode-mcp");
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
            ..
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
            image: ImageMatch::Stale,
            blocker: live_process(&active, old.pid() as u32),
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
    let error = observe_known_live_sources(&current, std::slice::from_ref(&active)).unwrap_err();
    assert!(
        matches!(error, NativeSourceProcessError::KnownLiveBinary { process: "svode-mcp", pid }
        if pid == old.pid() as u32 || pid == new.pid() as u32)
    );
    assert!(error.to_string().contains("svode-mcp"));
    assert!(!error.to_string().contains(root.to_str().unwrap()));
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
fn native_process_direct_parent_and_image_reject_later_generation() {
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
    assert!(expected.matches_loaded(&first));
    assert!(!wrong.matches_loaded(&first));
    drop(child);
    assert!(!first.is_current());
    assert!(!expected.matches_loaded(&first));

    let other = FixtureChild::spawn(&executable, b'A');
    let later = observe_same_account_process(other.pid()).unwrap();
    assert!(later.is_direct_child_of(&parent));
    assert!(expected.matches_loaded(&later));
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
            .env("SVODE_NATIVE_PARENT_FIXTURE_EXE", &parent)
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
    let parent_exe = PathBuf::from(std::env::var_os("SVODE_NATIVE_PARENT_FIXTURE_EXE").unwrap());
    let source = observe_executable_source(&parent_exe).unwrap();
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
