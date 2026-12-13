#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::collections::BTreeMap;
use std::fs::{self, File, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use svode_core::project::scaffold;
use svode_core::runtime::device;
use svode_install::{Layout, effective_home};
use tokio::process::Command;
use tokio::time::timeout;

const BINARY: &str = env!("CARGO_BIN_EXE_svode-server");
const IDENTIFIER: &str = "svode-prehost";
const RESTART: &str = "SVODE_INSTALL_RESTART";
const PENDING: &str = "INSTALL_LEGACY_TRANSITION_PENDING";
const UNKNOWN: &str = "INSTALL_LEGACY_COMPLETION_UNVERIFIED";
const CONTENDED: &str = "INSTALL_UPDATE_IN_PROGRESS";

struct Fixture {
    home: tempfile::TempDir,
    layout: Layout,
    config: PathBuf,
    project: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::in_directory(Path::new("/tmp"))
    }

    fn in_directory(parent: &Path) -> Self {
        let home = tempfile::Builder::new()
            .prefix("svp-")
            .tempdir_in(parent)
            .unwrap();
        fs::set_permissions(home.path(), Permissions::from_mode(0o700)).unwrap();
        // The actual production lookup still uses the real effective user.
        // Never change that account's own home or product config.
        assert_ne!(
            home.path().canonicalize().unwrap(),
            effective_home().unwrap()
        );
        let layout = Layout::at(home.path().join(".svode"));
        let base = if cfg!(target_os = "macos") {
            home.path().join("Library/Application Support")
        } else {
            home.path().join("config")
        };
        let config = base.join(IDENTIFIER);
        let project = home.path().join("project");
        scaffold::scaffold(&project, "Prehost", "", "", scaffold::Storage::Own).unwrap();
        Self {
            home,
            layout,
            config,
            project,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(BINARY);
        command
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_DATA_HOME", self.home.path().join("data"))
            .env(device::PRODUCT_IDENTIFIER_ENV, IDENTIFIER)
            .env_remove(RESTART)
            .current_dir(self.home.path())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    fn pending(&self) {
        device::create_config_dir(self.layout.root()).unwrap();
        fs::write(
            self.layout.root().join("pending-install.json"),
            br#"{"legacy_transition":{}}"#,
        )
        .unwrap();
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, Entry> {
        fn visit(path: &Path, entries: &mut BTreeMap<PathBuf, Entry>) {
            let metadata = fs::symlink_metadata(path).unwrap();
            let content = if metadata.is_file() {
                fs::read(path).unwrap()
            } else {
                Vec::new()
            };
            entries.insert(
                path.to_owned(),
                Entry {
                    mode: metadata.mode(),
                    inode: metadata.ino(),
                    modified: metadata.modified().unwrap(),
                    content,
                },
            );
            if metadata.is_dir() {
                for child in fs::read_dir(path).unwrap() {
                    visit(&child.unwrap().path(), entries);
                }
            }
        }
        let mut entries = BTreeMap::new();
        visit(self.home.path(), &mut entries);
        entries
    }

    async fn all_routes_refused(&self, expected: &str) {
        let project = self.project.to_str().unwrap();
        let before = self.snapshot();
        for args in [
            &["start", "--project", project][..],
            &["--project", project],
            &["--serve-on-demand"],
            &["--serve-permanent"],
            &["service", "enable", "--project", project],
            &["service", "disable", "--confirm", "none"],
            &["service", "status"],
            &["service", "--expected-machine", "not-verified", "status"],
            &["stdio-bridge"],
            &["stdio-bridge", "--join-only"],
            &["stop", "--confirm", "none"],
            &["update"],
            &["update", "--confirm", "none"],
            &["status"],
        ] {
            let output = run(self.command().args(args)).await;
            assert_refusal(&output, expected, args);
            assert_eq!(
                self.snapshot(),
                before,
                "{args:?}: expected {expected} without effects"
            );
        }
    }

    async fn parse_only(&self) {
        let before = self.snapshot();
        for arg in ["--help", "-h", "--version", "-V"] {
            let output = run(self.command().arg(arg).env(RESTART, "invalid")).await;
            assert!(output.status.success(), "{arg}: {output:?}");
            assert!(output.stderr.is_empty(), "{arg}: {output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            if matches!(arg, "--help" | "-h") {
                assert!(text.starts_with("Usage:"));
            } else {
                assert_eq!(
                    text.trim(),
                    concat!("svode-server ", env!("CARGO_PKG_VERSION"))
                );
            }
        }
        assert_eq!(self.snapshot(), before);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    mode: u32,
    inode: u64,
    modified: std::time::SystemTime,
    content: Vec<u8>,
}

async fn run(command: &mut Command) -> Output {
    timeout(Duration::from_secs(5), command.output())
        .await
        .expect("direct ingress must not wait for a server or installation lock")
        .unwrap()
}

fn assert_refusal(output: &Output, expected: &str, route: &[&str]) {
    let context = || format!("{route:?}: expected {expected}: {output:?}");
    assert_eq!(output.status.code(), Some(1), "{}", context());
    assert!(output.stdout.is_empty(), "{}", context());
    assert!(
        String::from_utf8_lossy(&output.stderr).starts_with(&format!("svode-server: {expected}:")),
        "{}",
        context()
    );
}

#[tokio::test]
async fn direct_prehost_refuses_pending_without_config_installation_or_project_effects() {
    let fixture = Fixture::new();
    fixture.pending();
    assert!(!fixture.config.exists());
    fixture.all_routes_refused(PENDING).await;
    fixture.parse_only().await;
    assert!(!fixture.config.exists());

    // Reserved root artifacts are refused by name, not reopened as a
    // receipt. Neither their permissions nor old contents authorize work.
    let journal = fixture.layout.root().join("pending-install.json");
    let completed = fixture.layout.root().join(".legacy-completed.json");
    fs::rename(&journal, &completed).unwrap();
    let before = fixture.snapshot();
    assert_eq!(
        fixture.layout.guard_ordinary_pending().unwrap_err().code,
        UNKNOWN
    );
    assert_eq!(fixture.snapshot(), before);
    fixture.all_routes_refused(UNKNOWN).await;
    fs::remove_file(&completed).unwrap();

    // Malformed bytes are equally unsupported at the reserved root name.
    fs::write(&completed, b"{malformed").unwrap();
    fs::set_permissions(&completed, Permissions::from_mode(0o600)).unwrap();
    fixture.all_routes_refused(UNKNOWN).await;
    fs::remove_file(completed).unwrap();

    // Malformed ordinary journal data is invalid, not an absent update.
    fs::write(&journal, b"{malformed").unwrap();
    fixture.all_routes_refused("INSTALL_UPDATE_INVALID").await;
    fs::remove_file(&journal).unwrap();

    // Losing the journal while retirement evidence survives still refuses.
    device::create_config_dir(&fixture.layout.root().join(".legacy-retired")).unwrap();
    fixture.all_routes_refused(UNKNOWN).await;
    assert!(!fixture.config.exists());
}

#[tokio::test]
async fn direct_prehost_refuses_existing_socket_before_any_probe() {
    let fixture = Fixture::new();
    fixture.pending();
    // A listen-only sentinel at the actual Interface address detects even
    // a passive status probe. Nothing behind it serves or accepts work.
    let state = fixture.config.join(".rt");
    device::create_config_dir(&state).unwrap();
    let socket = state.join("s");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    fixture.all_routes_refused(PENDING).await;
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn direct_prehost_refusal_precedes_inherited_restart_and_rollback() {
    let fixture = Fixture::new();
    fixture.pending();
    let before = fixture.snapshot();
    // Use a real descriptor of this fixture's physical root with the same
    // shared lock as an ordinary exec handoff. The migration refusal must
    // precede adoption of even this descriptor, not merely reject a typo.
    let lease = File::open(fixture.layout.root()).unwrap();
    lease.lock_shared().unwrap();
    let fd = lease.as_raw_fd();
    let mut command = fixture.command();
    command
        .env(RESTART, format!("standalone-0.0.11-next:{fd}"))
        .arg("--project")
        .arg(&fixture.project);
    // SAFETY: the child only changes the inherited descriptor's FD flags
    // before exec. The parent keeps the physical descriptor/lease alive.
    unsafe {
        command.pre_exec(move || {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    assert_refusal(
        &run(&mut command).await,
        PENDING,
        &[
            "--project",
            fixture.project.to_str().unwrap(),
            "(inherited root handoff)",
        ],
    );
    assert_eq!(fixture.snapshot(), before);
    assert!(!fixture.config.exists());
    assert_refusal(
        &run(fixture
            .command()
            .arg("--serve-on-demand")
            .env(RESTART, "invalid"))
        .await,
        PENDING,
        &["--serve-on-demand", "(invalid handoff)"],
    );
    assert_eq!(fixture.snapshot(), before);

    // Even a clean ordinary root is not proof if the existing parent
    // transaction is contended. Neither a repair nor a guessed handoff lock.
    drop(lease);
    fs::remove_file(fixture.layout.root().join("pending-install.json")).unwrap();
    let parent = File::open(fixture.home.path()).unwrap();
    parent.lock().unwrap();
    fixture.all_routes_refused(CONTENDED).await;
    fixture.parse_only().await;
}

#[tokio::test]
async fn direct_prehost_ordinary_passive_and_parse_only_preserve_output() {
    let fixture = Fixture::new();
    let before = fixture.snapshot();
    fixture.parse_only().await;
    for (arguments, expected) in [
        (
            &["status"][..],
            json!({
                "outcome": "not_running",
                "installation": { "active": null, "activeId": null, "pending": null },
            }),
        ),
        (
            &["service", "status"],
            json!({
                "enabled": false, "cleanupPending": false, "projects": [],
                "runtime": null, "guarantees": null,
            }),
        ),
        (&["service", "disable"], json!({"outcome": "disabled"})),
        (&["stop"], json!({"outcome": "not_running"})),
    ] {
        let output = run(fixture.command().args(arguments)).await;
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            expected
        );
    }
    let bridge = run(fixture.command().args(["stdio-bridge", "--join-only"])).await;
    assert_eq!(bridge.status.code(), Some(1));
    assert!(bridge.stdout.is_empty());
    assert_eq!(
        String::from_utf8(bridge.stderr).unwrap(),
        "svode-server: Svode runtime is not running. Connect explicitly to start it.\n"
    );
    assert_eq!(fixture.snapshot(), before);
    assert!(!fixture.config.exists());
    assert!(!fixture.layout.root().exists());
}

#[tokio::test]
async fn passive_probes_never_initialize_an_installed_standalone_or_wait_for_first_publication() {
    // macOS /tmp can assign the wheel group to new directories. Use the
    // account's temp directory for this passive, socket-free fixture.
    let fixture = Fixture::in_directory(&std::env::temp_dir());
    let home = fixture.home.path().canonicalize().unwrap();
    let layout = Layout::at(home.join(".svode"));
    let source = home.join("source");
    fs::create_dir_all(source.join("bin")).unwrap();
    for binary in svode_install::RUNTIME_BINARIES {
        // Only the installer's publication check may run a stub.
        svode_testkit::write_executable(
            source.join("bin").join(binary),
            b"#!/bin/sh\n[ \"$#\" -eq 1 ] && [ \"$1\" = --version ]\n",
        )
        .unwrap();
    }
    let plugin = source.join(svode_install::PAYLOAD).join(".claude-plugin");
    fs::create_dir_all(&plugin).unwrap();
    fs::write(plugin.join("plugin.json"), "{}").unwrap();
    svode_install::install_standalone(&layout, &source, svode_install::VERSION).unwrap();
    let server = layout.active().unwrap().server_binary();
    let (lease, _) = layout.acquire_standalone_first_open_lease(&server).unwrap();
    let before = fixture.snapshot();
    let probes = [
        &["status"][..],
        &["stop"],
        &["service", "status"],
        &["stdio-bridge", "--join-only"],
    ];
    for args in probes {
        let output = run(fixture.command().args(args)).await;
        if args[0] == "stdio-bridge" {
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains("not running"));
        } else {
            assert!(output.status.success(), "{args:?}: {output:?}");
        }
        assert_eq!(fixture.snapshot(), before);
    }
    // The real server must classify contention before opening the host
    // or waiting for the installer, even for an otherwise passive probe.
    let _publication = layout.try_first_open_transaction(&lease).unwrap();
    for args in probes {
        assert_refusal(&run(fixture.command().args(args)).await, CONTENDED, args);
        assert_eq!(fixture.snapshot(), before);
    }
    assert!(!fixture.config.exists());
}
