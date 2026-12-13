use super::*;
use crate::local::{AcceptedAgent, AgentListener, Placement};
use std::process::Command;
use tokio::net::UnixStream;

const FIXTURE_CASE: &str = "SVODE_NATIVE_PTY_PEER_FIXTURE_CASE";
pub(super) const SHELL_READY: &str = "SVODE_NATIVE_PTY_PEER_SHELL_READY";
const SHELL_RELEASE: &str = "SVODE_NATIVE_PTY_PEER_SHELL_RELEASE";

/// Actual clean login shell, isolated from the user's startup scripts. The
/// test subprocess owns its environment; never alter concurrent tests or
/// the working user's HOME. The optional gate keeps the original shell in
/// foreground until a real competing attach/input crosses the boundary.
fn in_clean_fixture_shell(case: &str, gated: bool) -> bool {
    let harness_module = module_path!().split_once("::").unwrap().1;
    in_clean_fixture_shell_for(case, &format!("{harness_module}::{case}"), gated)
}

pub(crate) fn in_clean_fixture_shell_for(case: &str, test_path: &str, gated: bool) -> bool {
    if std::env::var(FIXTURE_CASE).as_deref() == Ok(case) {
        return true;
    }
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join(".bash_profile"),
        r#"
printf ready > "$SVODE_NATIVE_PTY_PEER_SHELL_READY"
if [ -n "$SVODE_NATIVE_PTY_PEER_SHELL_RELEASE" ]; then
    deadline=$((SECONDS+8))
    while [ ! -f "$SVODE_NATIVE_PTY_PEER_SHELL_RELEASE" ]; do
        [ "$SECONDS" -lt "$deadline" ] || exit 71
    done
fi
"#,
    )
    .unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", test_path, "--include-ignored", "--nocapture"])
        .env(FIXTURE_CASE, case)
        .env("HOME", home.path())
        .env("SHELL", "/bin/bash")
        .env(SHELL_READY, home.path().join("ready"))
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .env_remove("ZDOTDIR")
        .env_remove(SHELL_RELEASE);
    if gated {
        child.env(SHELL_RELEASE, home.path().join("release"));
    }
    assert!(child.status().unwrap().success());
    false
}

pub(crate) struct NativeFixture {
    fixture: Fixture,
    executable: PathBuf,
    endpoint: PathBuf,
    placement: Placement,
}

impl NativeFixture {
    fn new() -> Self {
        Self::new_for(Placement::Desktop)
    }

    fn new_for(placement: Placement) -> Self {
        // Keep the actual dormant Agent endpoint short enough on macOS.
        let temp = tempfile::Builder::new()
            .prefix("svode-pty-peer-")
            .tempdir_in("/tmp")
            .unwrap();
        let fixture = Fixture::with_temp(temp);
        Self::from_fixture(fixture, placement)
    }

    /// Reuse the exact accepting owner, physical source and writer
    /// registry of the existing ordinary native fixture. Only the direct
    /// fixture executable and its markers need a separate scratch dir.
    pub(crate) fn for_accepting_owner(
        host: Arc<RuntimeHost>,
        owner: LocalOwner,
        lifecycle: Lifecycle,
        root: &Path,
        cwd: &Path,
        writers: WriterRegistry,
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = TerminalProject::resolve(
            host.config_dir(),
            host.identity().machine.id,
            host.identity().instance_id,
            root.to_str().unwrap(),
        )
        .unwrap();
        Self::from_fixture(
            Fixture {
                _temp: temp,
                manager: TerminalManager::new(writers),
                host,
                owner,
                lifecycle,
                project,
                cwd: cwd.to_path_buf(),
            },
            Placement::Standalone,
        )
    }

    pub(crate) fn manager(&self) -> &TerminalManager {
        &self.fixture.manager
    }

    pub(crate) fn start_prepared_direct(
        &self,
        projects: &crate::project_runtime::ProjectRuntime,
        name: &str,
    ) -> TerminalSession {
        let mut spawn = self.spawn_direct(name);
        spawn.command.args.extend([
            "repeat-peer".to_owned(),
            self.fixture
                .marker(&format!("{name}-late-request"))
                .to_str()
                .unwrap()
                .to_owned(),
        ]);
        let session = host_binding::hosted_pty(self, projects, &spawn);
        host_binding::prepared_start(
            self,
            host_binding::prepared_host(self, projects),
            session.clone(),
            spawn,
        );
        session
    }

    pub(crate) fn permit_late_peer(&self, name: &str) {
        fs::write(self.fixture.marker(&format!("{name}-late-request")), "").unwrap();
    }

    pub(crate) fn finish_prepared_direct(&self, name: &str, session: &TerminalSession) {
        fs::write(self.stop_file(name), "").unwrap();
        wait_for(&self.fixture.marker(name), "ran\n");
        self.manager().kill(&session.pty_id).unwrap();
    }

    fn from_fixture(fixture: Fixture, placement: Placement) -> Self {
        let root = fixture._temp.path().canonicalize().unwrap();
        let program = root.join("direct");
        let source = root.join("direct.c");
        fs::write(
            &source,
            r#"
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <poll.h>
#include <unistd.h>
#include <string.h>
#include <stdio.h>
#include <stdlib.h>

static int mark_transition(const char *path, const char *state) {
    FILE *marker = fopen(path, "w");
    if (!marker) return -1;
    if (fputs(state, marker) == EOF) { fclose(marker); return -1; }
    return fclose(marker);
}

static int connect_fixture(const char *path) {
    int sock = socket(AF_UNIX, SOCK_STREAM, 0);
    if (sock < 0) _exit(4);
    struct sockaddr_un addr = {0};
    addr.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof(addr.sun_path)) _exit(5);
    strcpy(addr.sun_path, path);
    if (connect(sock, (struct sockaddr *)&addr, sizeof(addr)) < 0) _exit(6);
    return sock;
}

int main(int argc, char **argv) {
    if (argc < 4) return 2;
    // These modes are only for the synthetic native process fixtures.
    // Keep the same original nested connector live across a benign exec
    // or cwd change so a changed argv is not mistaken for a dead peer.
    int changing_exec = argc >= 8 && strcmp(argv[4], "self-exec-original") == 0;
    int changed_exec = argc >= 8 && strcmp(argv[4], "self-exec-mutated") == 0;
    int resumed = changed_exec || (changing_exec && access(argv[6], F_OK) == 0);
    int changing_cwd = argc >= 8 && strcmp(argv[4], "change-cwd-fixture") == 0;
    int repeat_peer = argc >= 6 && strcmp(argv[4], "repeat-peer") == 0;
    pid_t child = resumed ? -1 : fork();
    if (child < 0 && !resumed) return 3;
    if (resumed && mark_transition(argv[7], changed_exec ? "altered" : "restored") != 0) return 10;
    if (child == 0) {
        int sock = connect_fixture(argv[1]);
        // One actual nested connector generation, two request-bound
        // sockets. The second may connect only after the fixture gate.
        if (repeat_peer) {
            pid_t parent = getppid();
            int open = 1;
            while (getppid() == parent && access(argv[5], F_OK) != 0 && access(argv[3], F_OK) != 0) {
                struct pollfd fd = {sock, POLLIN, 0};
                if (poll(&fd, 1, 25) != 0) { open = 0; break; }
            }
            if (open && getppid() == parent && access(argv[3], F_OK) != 0) {
                int later = connect_fixture(argv[1]);
                while (getppid() == parent && access(argv[3], F_OK) != 0) {
                    struct pollfd fds[2] = {{sock, POLLIN, 0}, {later, POLLIN, 0}};
                    if (poll(fds, 2, 25) != 0) break;
                }
                close(later);
            }
            close(sock);
            _exit(0);
        }
        // A harmless nested connector lives until the accepted side closes
        // or the test requests its normal exit through an isolated file.
        while (access(argv[3], F_OK) != 0) {
            struct pollfd fd = {sock, POLLIN, 0};
            int ready = poll(&fd, 1, 25);
            if (ready < 0) _exit(7);
            if (ready > 0) break;
        }
        close(sock);
        _exit(0);
    }
    int status;
    pid_t waited;
    int cwd_changed = 0;
    while ((waited = waitpid(child, &status, WNOHANG)) == 0) {
        if (changing_exec && !resumed && access(argv[5], F_OK) == 0) {
            argv[4] = (char *)"self-exec-mutated";
            execv(argv[0], argv);
            return 11;
        }
        if (changed_exec && access(argv[6], F_OK) == 0) {
            argv[4] = (char *)"self-exec-original";
            execv(argv[0], argv);
            return 12;
        }
        if (changing_cwd && !cwd_changed && access(argv[5], F_OK) == 0) {
            if (chdir(argv[6]) != 0 || mark_transition(argv[7], "changed") != 0) return 13;
            cwd_changed = 1;
        }
        usleep(15000);
    }
    if (waited < 0 || (!resumed && waited != child)
        || !WIFEXITED(status) || WEXITSTATUS(status) != 0) return 8;
    FILE *marker = fopen(argv[2], "a");
    if (!marker) return 9;
    fputs("ran\n", marker);
    return fclose(marker);
}
"#,
        )
        .unwrap();
        #[cfg(target_os = "macos")]
        let compiler = "/usr/bin/clang";
        #[cfg(target_os = "linux")]
        let compiler = "/usr/bin/cc";
        assert!(
            Command::new(compiler)
                .arg("-O2")
                .arg(source)
                .arg("-o")
                .arg(&program)
                .status()
                .unwrap()
                .success()
        );
        #[cfg(target_os = "macos")]
        assert!(
            Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-", "--timestamp=none"])
                .arg(&program)
                .status()
                .unwrap()
                .success()
        );
        let endpoint = fixture.host.config_dir().join(match placement {
            Placement::Desktop => ".rt/ad",
            Placement::Standalone => ".rt/as",
        });
        Self {
            fixture,
            executable: program,
            endpoint,
            placement,
        }
    }

    async fn listen(&self) -> AgentListener {
        AgentListener::bind(self.fixture.host.clone(), self.placement)
            .await
            .unwrap()
    }

    fn stop_file(&self, name: &str) -> PathBuf {
        self.fixture.marker(&format!("{name}-stop"))
    }

    fn spawn_direct(&self, name: &str) -> AgentTerminalSpawn {
        let mut spawn = self.fixture.spawn_request(name);
        spawn.command.program = self.executable.to_str().unwrap().to_owned();
        spawn.command.args = vec![
            self.endpoint.to_str().unwrap().to_owned(),
            self.fixture.marker(name).to_str().unwrap().to_owned(),
            self.stop_file(name).to_str().unwrap().to_owned(),
        ];
        spawn
    }

    fn pty(&self, spawn: &AgentTerminalSpawn) -> TerminalSession {
        self.pty_with_hold(
            spawn,
            TerminalHost::default(),
            Some(TerminalProjectHold::Embedded(Arc::new(
                self.fixture
                    .owner
                    .claim_project(&self.fixture.project.root)
                    .unwrap(),
            ))),
            Some(self.fixture.work()),
        )
    }

    fn pty_with_hold(
        &self,
        spawn: &AgentTerminalSpawn,
        host: TerminalHost,
        hold: Option<TerminalProjectHold>,
        work: Option<WorkLease>,
    ) -> TerminalSession {
        // Using the actual generated resume admission, not a shell stand-in.
        let ready = PathBuf::from(std::env::var_os(SHELL_READY).unwrap());
        let _ = fs::remove_file(&ready);
        if let Some(release) = std::env::var_os(SHELL_RELEASE) {
            let _ = fs::remove_file(release);
        }
        let session = self
            .fixture
            .manager
            .spawn_agent_shell_session(
                host,
                self.fixture.project.clone(),
                spawn,
                self.fixture.claim(spawn, Writer::Pty),
                hold,
                work,
            )
            .unwrap();
        wait_for(&ready, "ready");
        session
    }

    fn has_peer(&self, witness: &ManagedTerminalCommandWitness, peer: &AcceptedAgent) -> bool {
        self.fixture
            .manager
            .is_current_native_managed_peer(witness, peer)
    }
}

async fn accept(listener: &mut AgentListener) -> AcceptedAgent {
    tokio::time::timeout(Duration::from_secs(8), listener.accept())
        .await
        .expect("native child did not connect")
        .unwrap()
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_direct_peer_initial_command_outsider_and_later_same_command() {
    if !in_clean_fixture_shell(
        "native_direct_peer_initial_command_outsider_and_later_same_command",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new();
    let mut listener = native.listen().await;
    let spawn = native.spawn_direct("initial");
    let session = native.pty(&spawn);
    let witness = native.fixture.observed(session.clone(), spawn.clone());
    let peer = accept(&mut listener).await;
    assert!(
        native.has_peer(&witness, &peer),
        "exact initial nested peer"
    );
    let wrong_manager = TerminalManager::new(native.fixture.manager.writers().clone());
    assert!(!wrong_manager.is_current_native_managed_peer(&witness, &peer));

    // This second actual same-account connection has no parent relation to
    // the selected generated command, despite the live native PTY/writer.
    let outsider_stream = UnixStream::connect(&native.endpoint).await.unwrap();
    let outsider = accept(&mut listener).await;
    assert!(!native.has_peer(&witness, &outsider));
    drop(outsider);
    drop(outsider_stream);
    assert!(native.has_peer(&witness, &peer));

    // The originally captured child and actual peer terminate, with the
    // accepting stream/witness and the same original interactive shell held.
    fs::write(native.stop_file("initial"), "").unwrap();
    wait_for(&native.fixture.marker("initial"), "ran\n");
    assert!(!native.has_peer(&witness, &peer));
    assert!(native.fixture.manager.is_current_managed_command(&witness));
    drop(peer);
    fs::remove_file(native.stop_file("initial")).unwrap();

    // Deliver the *identical* literal generated argv as ordinary user input
    // to that surviving shell. No later process can inherit old evidence.
    native
        .fixture
        .manager
        .write(
            &session.pty_id,
            &agent_initial_shell_input(&spawn.command.program, &spawn.command.args),
        )
        .unwrap();
    let later = accept(&mut listener).await;
    assert!(!native.has_peer(&witness, &later));
    drop(later);
    wait_for(&native.fixture.marker("initial"), "ran\nran\n");
    native.fixture.manager.kill(&session.pty_id).unwrap();
    assert!(!native.fixture.manager.is_current_managed_command(&witness));
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_direct_peer_refuses_selected_wrapper_image_mismatch() {
    if !in_clean_fixture_shell(
        "native_direct_peer_refuses_selected_wrapper_image_mismatch",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new();
    let mut listener = native.listen().await;
    let wrapper = native.executable.with_file_name("not-direct-wrapper");
    svode_testkit::write_executable(&wrapper, b"#!/bin/sh\nexec \"$@\"\n").unwrap();
    let mut spawn = native.spawn_direct("wrong-image");
    spawn.command.args.insert(0, spawn.command.program.clone());
    spawn.command.program = wrapper.to_str().unwrap().to_owned();
    let session = native.pty(&spawn);
    let witness = native.fixture.observed(session.clone(), spawn);
    let peer = accept(&mut listener).await;
    assert!(native.fixture.manager.is_current_managed_command(&witness));
    assert!(!native.has_peer(&witness, &peer));
    drop(peer);
    wait_for(&native.fixture.marker("wrong-image"), "ran\n");
    native.fixture.manager.kill(&session.pty_id).unwrap();
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_direct_peer_retires_original_claim_on_relink_and_retirement() {
    if !in_clean_fixture_shell(
        "native_direct_peer_retires_original_claim_on_relink_and_retirement",
        false,
    ) {
        return;
    }
    let native = NativeFixture::new();
    let mut listener = native.listen().await;
    let spawn = native.spawn_direct("relinked");
    let session = native.pty(&spawn);
    let witness = native.fixture.observed(session.clone(), spawn.clone());
    let peer = accept(&mut listener).await;
    assert!(native.has_peer(&witness, &peer));
    native
        .fixture
        .manager
        .follow_current_sessions(&[CurrentPtySession {
            pty_id: session.pty_id.clone(),
            agent_session_id: "codex:other".into(),
            source: spawn.source.clone(),
            source_session_id: "other".into(),
            approximate: false,
        }])
        .unwrap();
    assert!(!native.has_peer(&witness, &peer));
    native
        .fixture
        .manager
        .follow_current_sessions(&[CurrentPtySession {
            pty_id: session.pty_id.clone(),
            agent_session_id: spawn.agent_session_id,
            source: spawn.source,
            source_session_id: spawn.source_session_id,
            approximate: false,
        }])
        .unwrap();
    assert!(!native.has_peer(&witness, &peer));
    drop(peer);
    wait_for(&native.fixture.marker("relinked"), "ran\n");
    native.fixture.manager.kill(&session.pty_id).unwrap();

    let spawn = native.spawn_direct("retired");
    let session = native.pty(&spawn);
    let witness = native.fixture.observed(session.clone(), spawn);
    let peer = accept(&mut listener).await;
    assert!(native.has_peer(&witness, &peer));
    // Keep the live actual child and accepted stream until the existing PTY
    // owner initiates its ordinary retirement/shutdown; no proof survives it.
    native.fixture.manager.kill(&session.pty_id).unwrap();
    assert!(!native.has_peer(&witness, &peer));
}

#[tokio::test]
#[ignore = "requires native Unix private socket, PTY and compiler (macOS signing where applicable)"]
async fn native_direct_peer_competing_input_and_attach_cancel_pending_capture() {
    if !in_clean_fixture_shell(
        "native_direct_peer_competing_input_and_attach_cancel_pending_capture",
        true,
    ) {
        return;
    }
    let native = NativeFixture::new();
    let mut listener = native.listen().await;
    for attach in [false, true] {
        let name = if attach {
            "competing-attach"
        } else {
            "competing-input"
        };
        let spawn = native.spawn_direct(name);
        let session = native.pty(&spawn);
        let manager = native.fixture.manager.clone();
        let owner_session = session.clone();
        let (publish, get_witness) = mpsc::sync_channel(1);
        let start = thread::spawn(move || {
            manager.start_agent_command_observed(owner_session, spawn, |witness| {
                publish.send(witness).unwrap();
                Ok(())
            })
        });
        let witness = get_witness.recv_timeout(Duration::from_secs(3)).unwrap();
        // Original shell is foreground in its own startup gate; actual
        // generated input is queued, but the direct command cannot have
        // started. Verify a pending capture, not an already refused one.
        {
            let sessions = native.fixture.manager.sessions.lock().unwrap();
            let prepared = sessions[&session.pty_id].generated_resume.as_ref().unwrap();
            assert!(
                prepared
                    .native_capture
                    .as_ref()
                    .is_some_and(|capture| capture.is_pending())
            );
        }
        if attach {
            let view = native
                .fixture
                .manager
                .attach_panel(
                    &native.fixture.project,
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
            drop(view); // a brief competing attach still invalidates capture
        } else {
            native
                .fixture
                .manager
                .write(&session.pty_id, ":\n")
                .unwrap();
        }
        fs::write(std::env::var_os(SHELL_RELEASE).unwrap(), "").unwrap();
        start.join().unwrap().unwrap();
        let peer = accept(&mut listener).await;
        assert!(native.fixture.manager.is_current_managed_command(&witness));
        assert!(!native.has_peer(&witness, &peer));
        drop(peer);
        wait_for(&native.fixture.marker(name), "ran\n");
        native.fixture.manager.kill(&session.pty_id).unwrap();
    }
}

#[path = "managed_command_host_tests.rs"]
mod host_binding;

#[path = "managed_command_argv_tests.rs"]
mod argv_binding;
