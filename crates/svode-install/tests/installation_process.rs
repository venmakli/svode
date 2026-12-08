//! The stable location through real processes: the installer and the
//! launchers run as the built `svode-launcher` binary in a temporary HOME,
//! desktop ownership through the library as the desktop app calls it.
//! Runtime binaries are scripts that print which runtime they belong to.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use serde_json::Value;
use svode_install::host_inspection::{HostInspection, HostInstallation};
use svode_install::{
    DesktopRuntime, Layout, LegacyBootBoundary, LegacyBootGeneration, LegacyBootObservation,
    LegacyBootPlatform, LegacyRetiredInventory, LegacyTransitionBinding, LegacyTransitionProgress,
    Ownership, RuntimeKind, SERVER_BINARY, ServingBundle, StandaloneInstall, install_delivered,
    install_standalone, take_desktop_ownership, uninstall_standalone,
};
use tempfile::TempDir;

const LAUNCHER: &str = env!("CARGO_BIN_EXE_svode-launcher");

/// Starts a launcher of `~/.svode/bin`. When a test takes desktop ownership,
/// the product `install_launchers` writes them in this process, so on Linux
/// a parallel test that forks meanwhile keeps the file open for writing until
/// its child execs, and exec fails with ETXTBSY; the next attempt succeeds.
/// The files a test writes itself come from `svode_testkit` and start at once.
trait Run {
    fn run(&mut self) -> Output;
    fn start(&mut self) -> Child;
}

impl Run for Command {
    fn run(&mut self) -> Output {
        retry_busy(|| self.output())
    }

    fn start(&mut self) -> Child {
        retry_busy(|| self.spawn())
    }
}

fn retry_busy<T>(mut start: impl FnMut() -> std::io::Result<T>) -> T {
    for _ in 0..50 {
        match start() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            result => return result.unwrap(),
        }
    }
    start().unwrap()
}

struct Machine {
    _dir: TempDir,
    home: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        Self { _dir: dir, home }
    }

    fn layout(&self) -> Layout {
        Layout::at(self.home.join(".svode"))
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("SHELL", "/bin/zsh")
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&self.home);
        command
    }

    /// An unpacked standalone archive whose binaries print `marker`.
    fn archive(&self, marker: &str) -> PathBuf {
        let root = self.home.join(format!("Downloads/svode-{marker}"));
        runtime_files(&root.join("bin"), &root.join("plugins/svode"), marker);
        root
    }

    /// An installed desktop app whose binaries print `marker`.
    fn desktop(&self, marker: &str) -> (PathBuf, PathBuf) {
        let bundle = self
            .home
            .join(format!("Applications/Svode-{marker}.app/Contents"));
        let (binaries, payload) = (bundle.join("MacOS"), bundle.join("Resources/plugins/svode"));
        runtime_files(&binaries, &payload, marker);
        (binaries, payload)
    }

    fn install(&self, archive: &Path) -> Output {
        self.command(&archive.join("bin/svode-launcher"))
            .arg("install")
            .output()
            .unwrap()
    }

    fn uninstall(&self) -> Output {
        self.command(&self.layout().active_binary("svode-launcher"))
            .arg("uninstall")
            .output()
            .unwrap()
    }

    fn inspect_host(&self) -> HostInspection {
        let output = self
            .command(Path::new(LAUNCHER))
            .env("USER", "not-the-account")
            .arg("inspect-host")
            .run();
        assert!(output.status.success(), "{}", stderr(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn inspect_portable(&self) -> HostInspection {
        svode_install::portable_inspection::parse(&self.portable_output()).unwrap()
    }

    fn portable_output(&self) -> Vec<u8> {
        let mut process = self
            .command(Path::new("/bin/sh"))
            .arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .start();
        process
            .stdin
            .take()
            .unwrap()
            .write_all(svode_install::portable_inspection::SCRIPT.as_bytes())
            .unwrap();
        let output = process.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        let mut stdout = b"login shell banner\n".to_vec();
        stdout.extend(output.stdout);
        stdout
    }

    /// Runs the `svode` launcher and returns its stdout.
    fn svode(&self) -> String {
        let output = self
            .command(&self.layout().launcher("svode"))
            .arg("--version")
            .run();
        assert!(output.status.success(), "{}", stderr(&output));
        stdout(&output)
    }
}

fn runtime_files(binaries: &Path, payload: &Path, marker: &str) {
    fs::create_dir_all(binaries).unwrap();
    for name in [
        "svode",
        "svode-mcp",
        "svode-lfs",
        svode_install::SERVER_BINARY,
    ] {
        let path = binaries.join(name);
        svode_testkit::write_executable(&path, format!("#!/bin/sh\necho \"{name} {marker} $*\"\n"))
            .unwrap();
    }
    svode_testkit::write_executable(binaries.join("svode-launcher"), fs::read(LAUNCHER).unwrap())
        .unwrap();
    fs::create_dir_all(payload.join(".claude-plugin")).unwrap();
    fs::create_dir_all(payload.join("skills/svode")).unwrap();
    fs::write(
        payload.join(".claude-plugin/plugin.json"),
        format!("{{\"version\":\"{marker}\"}}"),
    )
    .unwrap();
    fs::write(payload.join("skills/svode/SKILL.md"), marker).unwrap();
}

fn take_desktop(machine: &Machine, binaries: &Path, payload: &Path) -> Ownership {
    take_desktop_ownership(
        &machine.layout(),
        &DesktopRuntime {
            binaries,
            payload,
            version: "0.0.8",
        },
    )
    .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn payload_marker(layout: &Layout) -> String {
    fs::read_to_string(layout.payload().join("skills/svode/SKILL.md")).unwrap()
}

fn runtime_dirs(layout: &Layout) -> usize {
    fs::read_dir(layout.root().join("runtimes"))
        .unwrap()
        .count()
}

#[test]
fn host_inspection_distinguishes_clean_legacy_bridged_desktop_and_unknown_installations() {
    let machine = Machine::new();
    let layout = machine.layout();
    fs::set_permissions(&machine.home, fs::Permissions::from_mode(0o500)).unwrap();
    let report = machine.inspect_host();
    assert_eq!(machine.inspect_portable(), report);
    assert_eq!(report.installation, HostInstallation::Absent);
    let id = Command::new("/usr/bin/id").arg("-un").run();
    assert_eq!(report.account, stdout(&id).trim_end());
    assert_eq!(report.operating_system, std::env::consts::OS);
    #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
    assert_eq!(report.architecture, std::env::consts::ARCH);
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    assert!(matches!(report.architecture.as_str(), "aarch64" | "x86_64"));
    assert!(fs::read_dir(&machine.home).unwrap().next().is_none());
    fs::set_permissions(&machine.home, fs::Permissions::from_mode(0o700)).unwrap();

    symlink("missing-installation", layout.root()).unwrap();
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Unknown { .. }
    ));
    assert!(matches!(
        machine.inspect_portable().installation,
        HostInstallation::Unknown { .. }
    ));
    fs::remove_file(layout.root()).unwrap();

    let archive = machine.archive("legacy");
    install_standalone(&layout, &archive, "0.0.7").unwrap();
    let runtime = layout.active().unwrap();
    assert!(runtime.record.ssh_bridge);
    let manifest = runtime.dir.join("runtime.json");
    let mut record = runtime.record;
    record.ssh_bridge = false;
    fs::write(&manifest, serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Installed { active, pending: None }
            if active.kind == RuntimeKind::Standalone
                && active.version == "0.0.7"
                && !active.ssh_bridge
    ));

    assert_eq!(machine.inspect_portable(), machine.inspect_host());

    // A bridge declared by the bundle is metadata. Inspection must never
    // run a program from the installed bundle, even to query its version.
    record.ssh_bridge = true;
    let bridged = serde_json::to_vec(&record).unwrap();
    fs::write(&manifest, &bridged).unwrap();
    svode_testkit::write_executable(
        runtime.dir.join("bin").join(SERVER_BINARY),
        "#!/bin/sh\nprintf touched > \"$HOME/probe-ran-installed-code\"\n",
    )
    .unwrap();
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Installed { active, pending: None }
            if active.kind == RuntimeKind::Standalone && active.ssh_bridge
    ));
    assert_eq!(machine.inspect_portable(), machine.inspect_host());
    assert!(!machine.home.join("probe-ran-installed-code").exists());
    assert_eq!(fs::read(&manifest).unwrap(), bridged);

    fs::write(&manifest, br#"{"kind":"unrecognized","version":"0.0.7"}"#).unwrap();
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Unknown { code, .. } if code == "INVALID_RUNTIME"
    ));
    assert!(matches!(
        machine.inspect_portable().installation,
        HostInstallation::Unknown { .. }
    ));
    fs::write(&manifest, &bridged).unwrap();

    let (binaries, payload) = machine.desktop("desktop");
    take_desktop(&machine, &binaries, &payload);
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Installed { active, pending: None }
            if active.kind == RuntimeKind::Desktop
                && active.version == "0.0.8"
                && active.ssh_bridge
    ));
    assert_eq!(machine.inspect_portable(), machine.inspect_host());
    assert_eq!(fs::read(&manifest).unwrap(), bridged);
}

fn assert_portable_refusal(report: &HostInspection, code: &str) {
    use svode_install::host_inspection::{can_deliver, install_offer, negotiated_upgrade_offer};
    assert!(
        matches!(&report.installation, HostInstallation::Unknown { code: actual, .. } if actual == code),
        "{report:?}"
    );
    assert!(!can_deliver(report));
    assert_eq!(install_offer(report, "9.0.0"), None);
    assert_eq!(negotiated_upgrade_offer(report, "9.0.0"), None);
}

#[test]
fn portable_refusal_reserved_root_names_without_reading_artifacts_or_executing_bundle() {
    use svode_install::host_inspection::{can_deliver, consent_digest};
    let machine = Machine::new();
    let layout = machine.layout();
    let clean = machine.inspect_portable();
    assert_eq!(clean.installation, HostInstallation::Absent);
    assert!(can_deliver(&clean));
    assert!(!layout.root().exists());

    let archive = machine.archive("ordinary");
    install_standalone(&layout, &archive, "1.0.0").unwrap();
    let ordinary = machine.inspect_portable();
    assert!(can_deliver(&ordinary));
    assert_eq!(ordinary, machine.inspect_host());
    let digest = consent_digest(&ordinary).unwrap();
    let runtime = layout.active().unwrap();
    let manifest = runtime.dir.join("runtime.json");
    let manifest_bytes = fs::read(&manifest).unwrap();
    let current = fs::read_link(layout.root().join("current")).unwrap();
    // Any accidental execution would mutate the isolated home.
    for name in svode_install::RUNTIME_BINARIES {
        svode_testkit::write_executable(
            runtime.binary(name),
            "#!/bin/sh\nprintf touched > \"$HOME/portable-probe-executed\"\n",
        )
        .unwrap();
    }

    for (name, form) in [
        (".legacy-completed.json", "file"),
        (".legacy-retired", "directory"),
        (".legacy-completed.json.partial", "file"),
        (".legacy-foreign", "symlink"),
        (".legacy-", "directory"),
    ] {
        let path = layout.root().join(name);
        match form {
            "file" => fs::write(&path, b"partial or malformed").unwrap(),
            "directory" => fs::create_dir(&path).unwrap(),
            "symlink" => symlink("missing-legacy-target", &path).unwrap(),
            _ => unreachable!(),
        }
        let before = fs::symlink_metadata(&path).unwrap();
        let report = machine.inspect_portable();
        assert_portable_refusal(&report, "INSTALL_LEGACY_COMPLETION_UNVERIFIED");
        let after = fs::symlink_metadata(&path).unwrap();
        assert_eq!(before.ino(), after.ino());
        assert_eq!(before.mode(), after.mode());
        assert_eq!(before.mtime(), after.mtime());
        assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
        assert_eq!(
            fs::read_link(layout.root().join("current")).unwrap(),
            current
        );
        assert!(!machine.home.join("portable-probe-executed").exists());
        // An earlier approved ordinary report cannot bypass the native
        // writer's independent classifier under its installation lock.
        let stale =
            svode_install::install_delivered_with_consent(&layout, &archive, "1.1.0", &digest)
                .err()
                .expect("legacy evidence must invalidate prior consent");
        assert_eq!(stale.code, "INSTALL_CONSENT_STALE");
        assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
        assert!(!layout.root().join("pending-install.json").exists());
        if form == "directory" {
            fs::remove_dir(&path).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
        assert_eq!(machine.inspect_portable(), ordinary);
        assert_eq!(consent_digest(&machine.inspect_portable()).unwrap(), digest);
    }

    // A reserved namespace alone is not a clean installation.
    let empty = Machine::new();
    let root = empty.layout();
    fs::create_dir(root.root()).unwrap();
    symlink("missing", root.root().join(".legacy-retired")).unwrap();
    assert_portable_refusal(
        &empty.inspect_portable(),
        "INSTALL_LEGACY_COMPLETION_UNVERIFIED",
    );
    assert_eq!(fs::read_dir(root.root()).unwrap().count(), 1);
}

#[test]
fn portable_refusal_every_actual_runtime_record_and_genuine_incomplete_ordinary_stage() {
    use svode_install::host_inspection::{can_deliver, consent_digest};
    let machine = Machine::new();
    let layout = machine.layout();
    install_standalone(&layout, &machine.archive("ordinary"), "1.0.0").unwrap();
    let ordinary = machine.inspect_portable();
    assert!(can_deliver(&ordinary));
    let before_wire = machine.portable_output();
    let digest = consent_digest(&ordinary).unwrap();
    let runtimes = layout.root().join("runtimes");
    let record = layout.active().unwrap().record;
    let ordinary_bytes = serde_json::to_vec(&record).unwrap();
    let mut lineaged = record.clone();
    lineaged.legacy_lineage_sha256 = Some("a".repeat(64));
    let lineaged_bytes = serde_json::to_vec(&lineaged).unwrap();

    for id in [
        "desktop-1.0.0-orphan",
        "standalone-1.0.0-orphan",
        ".staging-desktop-1.0.0-orphan",
        ".staging-standalone-1.0.0-orphan",
        ".foreign-orphan",
    ] {
        let path = runtimes.join(id);
        fs::create_dir(&path).unwrap();
        let manifest = path.join("runtime.json");
        if id.starts_with(".staging-") {
            // Missing record is different from a present but unreadable one.
            assert_eq!(machine.portable_output(), before_wire);
        }
        fs::write(&manifest, &ordinary_bytes).unwrap();
        assert_eq!(machine.inspect_portable(), ordinary);
        assert_eq!(consent_digest(&machine.inspect_portable()).unwrap(), digest);
        fs::write(&manifest, &lineaged_bytes).unwrap();
        assert_portable_refusal(
            &machine.inspect_portable(),
            "INSTALL_LEGACY_COMPLETION_UNVERIFIED",
        );
        assert_eq!(fs::read(&manifest).unwrap(), lineaged_bytes);
        fs::remove_dir_all(path).unwrap();
    }

    // A selected lineaged generation is equally refusal-only, even with
    // neither a pending journal nor a surviving reserved root artifact.
    let active_manifest = layout.active().unwrap().dir.join("runtime.json");
    let active_bytes = fs::read(&active_manifest).unwrap();
    fs::write(&active_manifest, &lineaged_bytes).unwrap();
    assert_portable_refusal(
        &machine.inspect_portable(),
        "INSTALL_LEGACY_COMPLETION_UNVERIFIED",
    );
    fs::write(&active_manifest, active_bytes).unwrap();

    let stage = runtimes.join(".staging-desktop-1.0.0-incomplete");
    fs::create_dir(&stage).unwrap();
    let manifest = stage.join("runtime.json");
    let mut with_nul = ordinary_bytes.clone();
    with_nul.push(0);
    let mut oversized = ordinary_bytes.clone();
    oversized.resize(64 * 1024 + 1, b' ');
    for corrupt in [
        b"".to_vec(),
        b"invalid".to_vec(),
        br#"{"kind":"standalone","version":"1.0.0","legacyLineageSha256":null}"#.to_vec(),
        br#"{"kind":"standalone","version":"1.0.0","legacyLineageSha256":"bogus"}"#.to_vec(),
        br#"{"kind":"standalone","version":"1.0.0","imageSha256":123}"#.to_vec(),
        with_nul,
        oversized,
    ] {
        fs::write(&manifest, &corrupt).unwrap();
        assert_portable_refusal(&machine.inspect_portable(), "INVALID_RUNTIME");
        assert_eq!(fs::read(&manifest).unwrap(), corrupt);
    }
    fs::remove_file(&manifest).unwrap();
    symlink("missing", &manifest).unwrap();
    assert_portable_refusal(&machine.inspect_portable(), "INVALID_RUNTIME");
    assert!(fs::symlink_metadata(&manifest).unwrap().is_symlink());
    fs::remove_file(&manifest).unwrap();
    // Permission denial is a readable directory name, not absent staging.
    // Effective root may legitimately read a mode-000 directory.
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o000)).unwrap();
    if unsafe { libc::geteuid() } != 0 {
        assert_portable_refusal(&machine.inspect_portable(), "INVALID_RUNTIME");
    }
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(machine.portable_output(), before_wire);
    fs::remove_dir(&stage).unwrap();
    symlink("missing", &stage).unwrap();
    assert_portable_refusal(&machine.inspect_portable(), "INVALID_RUNTIME");
    fs::remove_file(stage).unwrap();
    assert_eq!(machine.inspect_portable(), ordinary);
    assert_eq!(machine.inspect_portable(), machine.inspect_host());
}

#[test]
fn portable_refusal_real_double_snapshot_mismatch_and_bounded_inventory() {
    use svode_install::portable_inspection::{MAX_OUTPUT, parse};
    let machine = Machine::new();
    let layout = machine.layout();
    install_standalone(&layout, &machine.archive("ordinary"), "1.0.0").unwrap();
    let ordinary = machine.portable_output();
    let artifact = layout.root().join(".legacy-completed.json");
    fs::write(&artifact, b"partial").unwrap();
    let reserved = machine.portable_output();
    let second = |data: &[u8], marker: &[u8]| {
        data.windows(marker.len())
            .enumerate()
            .filter(|(_, bytes)| *bytes == marker)
            .nth(1)
            .unwrap()
            .0
            + 1
    };
    let ordinary_end = second(&ordinary, b"\0present\0");
    let reserved_start = second(&reserved, b"\0present-legacy\0");
    let mut mismatched = ordinary[..ordinary_end].to_vec();
    mismatched.extend(&reserved[reserved_start..]);
    assert_portable_refusal(&parse(&mismatched).unwrap(), "INSTALL_UPDATE_IN_PROGRESS");
    let mut reversed = reserved[..reserved_start].to_vec();
    reversed.extend(&ordinary[ordinary_end..]);
    assert_portable_refusal(&parse(&reversed).unwrap(), "INSTALL_UPDATE_IN_PROGRESS");
    fs::remove_file(artifact).unwrap();

    // Do not infer lineage absence from an over-limit runtime inventory.
    let runtimes = layout.root().join("runtimes");
    for i in 0..129 {
        fs::create_dir(runtimes.join(format!(".staging-test-{i}"))).unwrap();
    }
    let bounded = machine.portable_output();
    assert!(bounded.len() < MAX_OUTPUT);
    assert_portable_refusal(&parse(&bounded).unwrap(), "INVALID_RUNTIME");
    for i in 0..129 {
        fs::remove_dir(runtimes.join(format!(".staging-test-{i}"))).unwrap();
    }
    for i in 0..257 {
        fs::write(layout.root().join(format!("extra-{i}")), b"").unwrap();
    }
    let bounded = machine.portable_output();
    assert!(bounded.len() < MAX_OUTPUT);
    assert_portable_refusal(&parse(&bounded).unwrap(), "INVALID_RUNTIME");
}

#[test]
fn legacy_journal_is_neither_an_ordinary_update_nor_activation_evidence() {
    let machine = Machine::new();
    let layout = machine.layout();
    let a = machine.archive("A");
    let b = machine.archive("B");
    install_standalone(&layout, &a, "1.1.0").unwrap();
    // Beginning a prepared legacy transition requires a private home
    // and stable root, independently of the fixture runner's umask.
    for path in [machine.home.as_path(), layout.root()] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let executable = layout.active_binary(SERVER_BINARY).canonicalize().unwrap();
    let binding = LegacyTransitionBinding {
        legacy_source_sha256: "a".repeat(64),
        candidate_content_sha256: "b".repeat(64),
        host_identity_sha256: "c".repeat(64),
        account_identity_sha256: "d".repeat(64),
    };
    let inventory = LegacyRetiredInventory {
        topology_sha256: "e".repeat(64),
        rollback_sha256: "f".repeat(64),
    };
    // An ordinary serving lease and a pending update still exclude a new
    // legacy operation. The lack of a lease later will not prove drainage.
    let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap() else {
        panic!("expected ordinary serving lease");
    };
    assert!(
        layout
            .begin_legacy_transition(&binding, &inventory)
            .is_err()
    );
    drop(lease);
    assert_eq!(
        layout
            .begin_legacy_transition(&binding, &inventory)
            .unwrap(),
        LegacyTransitionProgress::Retiring
    );
    layout
        .record_legacy_retired_topology(&binding, &inventory)
        .unwrap();

    let journal = layout.root().join("pending-install.json");
    let saved = fs::read(&journal).unwrap();
    let active = layout.active().unwrap().dir;
    let runtimes = fs::read_dir(layout.root().join("runtimes"))
        .unwrap()
        .count();
    assert_eq!(
        layout.install_status().unwrap_err().code,
        "INSTALL_LEGACY_TRANSITION_PENDING"
    );
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Unknown { code, .. } if code == "INSTALL_LEGACY_TRANSITION_PENDING"
    ));
    assert_eq!(machine.inspect_host(), machine.inspect_portable());

    assert!(layout.serving_bundle(&executable, None).is_err());
    assert!(install_delivered(&layout, &b, "1.2.0").is_err());
    assert!(layout.apply_idle_update().is_err());
    assert!(
        layout
            .reserve_restart(|_| panic!("never reserve"), || false)
            .is_err()
    );
    assert!(
        layout
            .confirm_update("standalone-next", "confirmation".to_string())
            .is_err()
    );
    assert!(
        layout
            .cancel_restart("standalone-next", "cancelled")
            .is_err()
    );
    assert!(layout.finish_restart("standalone-next").is_err());
    assert!(uninstall_standalone(&layout, |_| panic!("never run removal callback")).is_err());
    let (bin, payload) = machine.desktop("desktop");
    assert!(
        take_desktop_ownership(
            &layout,
            &DesktopRuntime {
                binaries: &bin,
                payload: &payload,
                version: "1.2.0"
            }
        )
        .is_err()
    );
    assert_eq!(fs::read(&journal).unwrap(), saved);
    assert_eq!(layout.active().unwrap().dir, active);
    assert_eq!(
        layout.active_binary(SERVER_BINARY).canonicalize().unwrap(),
        executable
    );
    assert_eq!(
        fs::read_dir(layout.root().join("runtimes"))
            .unwrap()
            .count(),
        runtimes
    );
}

#[test]
fn host_inspection_does_not_take_ownership_or_recover_interrupted_activation() {
    let machine = Machine::new();
    let layout = machine.layout();
    let a = machine.archive("A");
    let b = machine.archive("B");
    install_standalone(&layout, &a, "1.1.0").unwrap();
    let executable = layout.active_binary(SERVER_BINARY).canonicalize().unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap() else {
        panic!("installed process must retain its bundle");
    };
    install_delivered(&layout, &b, "1.2.0").unwrap();
    let pending_path = layout.root().join("pending-install.json");
    let waiting = fs::read(&pending_path).unwrap();
    fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o500)).unwrap();
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Installed { active, pending: Some(pending) }
            if active.version == "1.1.0" && pending.candidate.version == "1.2.0"
    ));
    assert_eq!(machine.inspect_portable(), machine.inspect_host());
    assert_eq!(fs::read(&pending_path).unwrap(), waiting);
    assert_eq!(
        layout.active_binary(SERVER_BINARY).canonicalize().unwrap(),
        executable
    );
    fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o700)).unwrap();

    let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
    let (transaction, handoff, candidate) = layout.publish_restart(&id, lease).unwrap();
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Unknown { code, .. } if code == "INSTALL_UPDATE_IN_PROGRESS"
    ));
    drop(transaction);
    drop(handoff);
    let interrupted = fs::read(&pending_path).unwrap();
    let published = fs::read_link(layout.root().join("current")).unwrap();
    fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o500)).unwrap();
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Unknown { code, .. } if code == "INSTALL_UPDATE_IN_PROGRESS"
    ));
    assert!(
        matches!(machine.inspect_portable().installation, HostInstallation::Unknown { code, .. } if code == "INSTALL_UPDATE_IN_PROGRESS")
    );
    assert_eq!(fs::read(&pending_path).unwrap(), interrupted);
    assert_eq!(
        fs::read_link(layout.root().join("current")).unwrap(),
        published
    );
    assert_eq!(
        layout.active_binary(SERVER_BINARY).canonicalize().unwrap(),
        candidate.canonicalize().unwrap()
    );
    fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o700)).unwrap();

    // Existing status still owns recovery after an explicit request.
    let recovered = layout.install_status().unwrap();
    assert_eq!(recovered.active.unwrap().version, "1.1.0");
    assert!(recovered.pending.unwrap().error.is_some());
}

#[test]
fn a_pending_update_is_inspectable_and_failed_startup_restores_the_active_bundle() {
    let machine = Machine::new();
    let layout = machine.layout();
    let a = machine.archive("A");
    let b = machine.archive("B");
    assert_eq!(
        install_standalone(&layout, &a, "1.1.0").unwrap(),
        StandaloneInstall::Active { previous: None }
    );
    let former = layout.active().unwrap().dir;
    let executable = layout.active_binary(SERVER_BINARY).canonicalize().unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap() else {
        panic!("installed process must retain its bundle");
    };
    assert!(matches!(
        install_delivered(&layout, &b, "1.2.0").unwrap(),
        StandaloneInstall::Pending { .. }
    ));
    assert_eq!(
        install_delivered(&layout, &a, "1.0.0").unwrap_err().code,
        "INSTALL_DOWNGRADE"
    );
    // A fresh process can recover the outcome of a lost installer response.
    let output = machine
        .command(&a.join("bin/svode-launcher"))
        .arg("status")
        .run();
    assert!(output.status.success(), "{}", stderr(&output));
    let saved: svode_install::InstallStatus = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(saved.active.unwrap().version, "1.1.0");
    let pending = saved.pending.unwrap();
    assert_eq!(pending.candidate.version, "1.2.0");
    assert_eq!(machine.svode(), "svode A --version\n");
    assert_eq!(payload_marker(&layout), "A");
    assert!(
        !layout
            .stop_when_unstaged(|| panic!("a prepared version must restart"))
            .unwrap()
    );
    assert!(
        layout
            .reserve_restart(|_| panic!("live work has no consent"), || true)
            .unwrap()
            .is_none()
    );
    layout
        .confirm_update(&pending.id, "stale-inventory".into())
        .unwrap();
    assert!(
        layout
            .reserve_restart(
                |token| {
                    assert_eq!(token, Some("stale-inventory"));
                    false
                },
                || true
            )
            .unwrap()
            .is_none()
    );
    assert!(
        !layout
            .install_status()
            .unwrap()
            .pending
            .unwrap()
            .confirmation_queued
    );
    let id = layout
        .reserve_restart(
            |token| {
                assert_eq!(token, None);
                true
            },
            || false,
        )
        .unwrap()
        .unwrap();
    assert_eq!(id, pending.id);
    let (transaction, handoff, candidate) = layout.publish_restart(&id, lease).unwrap();
    drop(transaction);
    assert_eq!(machine.svode(), "svode B --version\n");
    assert_eq!(payload_marker(&layout), "B");
    assert_eq!(
        layout.install_status().unwrap().active_id.as_deref(),
        Some(id.as_str())
    );
    assert!(!layout.apply_idle_update().unwrap());
    assert_eq!(
        install_delivered(&layout, &b, "1.3.0").unwrap_err().code,
        "INSTALL_UPDATE_IN_PROGRESS"
    );
    assert!(
        matches!(layout.serving_bundle(&candidate.canonicalize().unwrap(), None),
            Err(error) if error.code == "INSTALL_UPDATE_IN_PROGRESS"
        )
    );
    drop(handoff);
    assert_eq!(
        layout
            .cancel_restart(&id, "candidate could not run")
            .unwrap()
            .unwrap()
            .canonicalize()
            .unwrap(),
        executable,
    );
    assert_eq!(layout.active().unwrap().dir, former);
    assert_eq!(layout.standalone().unwrap().dir, former);
    assert_eq!(machine.svode(), "svode A --version\n");
    assert_eq!(payload_marker(&layout), "A");
    assert_eq!(
        layout
            .install_status()
            .unwrap()
            .pending
            .unwrap()
            .error
            .as_deref(),
        Some("candidate could not run")
    );
}

#[test]
fn the_delivered_standalone_cannot_override_pending_or_active_desktop_ownership() {
    let machine = Machine::new();
    let layout = machine.layout();
    let archive = machine.archive("A");
    install_standalone(&layout, &archive, "1.1.0").unwrap();
    let executable = layout.active_binary(SERVER_BINARY).canonicalize().unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap() else {
        panic!("installed process must retain its bundle");
    };
    assert!(matches!(
        install_delivered(&layout, &archive, "1.2.0").unwrap(),
        StandaloneInstall::Pending { .. }
    ));
    let (binaries, payload) = machine.desktop("D");
    assert!(matches!(
        take_desktop(&machine, &binaries, &payload),
        Ownership::Pending { .. }
    ));
    let pending = layout.install_status().unwrap().pending.unwrap();
    assert_eq!(pending.candidate.kind, RuntimeKind::Desktop);
    assert_eq!(
        install_delivered(&layout, &archive, "1.3.0")
            .unwrap_err()
            .code,
        "INSTALL_OWNER_CHANGED"
    );
    assert_eq!(
        layout.install_status().unwrap().pending.unwrap().id,
        pending.id
    );
    drop(lease);
    assert!(layout.apply_idle_update().unwrap());
    assert_eq!(machine.svode(), "svode D --version\n");
    assert_eq!(
        install_delivered(&layout, &archive, "1.3.0")
            .unwrap_err()
            .code,
        "INSTALL_OWNER_CHANGED"
    );
}

#[test]
fn a_clean_standalone_install_needs_no_desktop_and_gives_stable_launchers_and_path() {
    let machine = Machine::new();
    let output = machine.install(&machine.archive("A"));
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("it is the active runtime"),
        "{}",
        stdout(&output)
    );

    let layout = machine.layout();
    assert_eq!(machine.svode(), "svode A --version\n");
    let server = machine
        .command(&layout.active_binary(svode_install::SERVER_BINARY))
        .arg("--version")
        .run();
    assert!(server.status.success(), "{}", stderr(&server));
    assert_eq!(stdout(&server), "svode-server A --version\n");
    assert_eq!(
        layout.active().unwrap().record.kind,
        RuntimeKind::Standalone
    );
    assert_eq!(payload_marker(&layout), "A");
    // The payload is a copy: the unpacked archive can go.
    fs::remove_dir_all(machine.home.join("Downloads")).unwrap();
    assert_eq!(machine.svode(), "svode A --version\n");
    assert_eq!(payload_marker(&layout), "A");

    // Never a Svode project, no shell metacharacters in any client-facing path.
    assert!(!layout.root().join("config.json").exists());
    for path in [
        layout.launcher("svode"),
        layout.launcher("svode-mcp"),
        layout.payload(),
    ] {
        let relative = path.strip_prefix(&machine.home).unwrap().to_str().unwrap();
        assert!(
            relative
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "./-_".contains(c)),
            "{relative}"
        );
    }
    let zshrc = fs::read_to_string(machine.home.join(".zshrc")).unwrap();
    assert!(
        zshrc.contains("export PATH=\"$HOME/.svode/bin:$PATH\""),
        "{zshrc}"
    );
}

#[test]
fn an_update_switches_the_version_without_breaking_a_running_process() {
    let machine = Machine::new();
    let archive = machine.archive("A");
    svode_testkit::write_executable(
        archive.join("bin/svode-mcp"),
        "#!/bin/sh\necho started\nread line\necho \"svode-mcp A $line\"\n",
    )
    .unwrap();
    assert!(machine.install(&archive).status.success());
    let mut running = machine
        .command(&machine.layout().launcher("svode-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .start();
    let mut lines = BufReader::new(running.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "started");

    let output = machine.install(&machine.archive("B"));
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(machine.svode(), "svode B --version\n");
    assert_eq!(payload_marker(&machine.layout()), "B");
    assert_eq!(runtime_dirs(&machine.layout()), 1);

    running
        .stdin
        .take()
        .unwrap()
        .write_all(b"still here\n")
        .unwrap();
    assert_eq!(lines.next().unwrap().unwrap(), "svode-mcp A still here");
    assert!(running.wait().unwrap().success());
}

#[test]
fn desktop_then_standalone_keeps_the_desktop_runtime_and_only_adds_missing_launchers() {
    let machine = Machine::new();
    let (binaries, payload) = machine.desktop("D");
    assert!(matches!(
        take_desktop(&machine, &binaries, &payload),
        Ownership::Taken { previous: None }
    ));
    let layout = machine.layout();
    fs::remove_file(layout.launcher("svode-mcp")).unwrap();

    let output = machine.install(&machine.archive("A"));
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("Svode Desktop 0.0.8 is installed"),
        "{}",
        stdout(&output)
    );
    assert_eq!(machine.svode(), "svode D --version\n");
    assert!(layout.launcher("svode-mcp").is_file());
    assert!(layout.standalone().is_none());
    assert_eq!(payload_marker(&layout), "D");
    assert!(machine.home.join(".zshrc").is_file());

    // Removing the desktop app leaves no standalone runtime to fall back to.
    fs::remove_dir_all(machine.home.join("Applications")).unwrap();
    let output = machine.command(&layout.launcher("svode")).run();
    assert_eq!(output.status.code(), Some(69));
    assert!(
        stderr(&output).contains("Svode Desktop is no longer at"),
        "{}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("hint: Reinstall Svode Desktop"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn standalone_then_desktop_makes_the_desktop_active_and_keeps_the_standalone_runtime() {
    let machine = Machine::new();
    assert!(machine.install(&machine.archive("A")).status.success());
    let (binaries, payload) = machine.desktop("D");
    let taken = take_desktop(&machine, &binaries, &payload);
    let Ownership::Taken {
        previous: Some(previous),
    } = taken
    else {
        panic!("{taken:?}");
    };
    assert_eq!(previous.kind, RuntimeKind::Standalone);

    let layout = machine.layout();
    assert_eq!(machine.svode(), "svode D --version\n");
    assert_eq!(
        fs::read_link(layout.active_binary(svode_install::SERVER_BINARY)).unwrap(),
        binaries.join(svode_install::SERVER_BINARY),
    );
    assert_eq!(payload_marker(&layout), "D");
    assert_eq!(
        layout.standalone().unwrap().record.kind,
        RuntimeKind::Standalone
    );
    // A later start of the same desktop app changes nothing.
    assert_eq!(
        take_desktop(&machine, &binaries, &payload),
        Ownership::Unchanged
    );
    assert_eq!(runtime_dirs(&layout), 2);

    // Updating the inactive standalone runtime does not switch the version.
    let output = machine.install(&machine.archive("B"));
    assert!(
        stdout(&output).contains("stays the active runtime"),
        "{}",
        stdout(&output)
    );
    assert_eq!(machine.svode(), "svode D --version\n");
    assert_eq!(runtime_dirs(&layout), 2);

    // Without the desktop app the launcher moves to the standalone runtime.
    fs::remove_dir_all(machine.home.join("Applications")).unwrap();
    assert_eq!(machine.svode(), "svode B --version\n");
    assert_eq!(
        layout.active().unwrap().record.kind,
        RuntimeKind::Standalone
    );
    assert_eq!(payload_marker(&layout), "B");
}

#[test]
fn the_previous_layout_still_runs_its_launchers_and_desktop_can_refresh_it() {
    let machine = Machine::new();
    let (binaries, payload) = machine.desktop("D");
    take_desktop(&machine, &binaries, &payload);
    let layout = machine.layout();
    let old = layout.active().unwrap();
    fs::remove_file(old.binary(svode_install::SERVER_BINARY)).unwrap();

    assert_eq!(machine.svode(), "svode D --version\n");
    let mcp = machine
        .command(&layout.launcher("svode-mcp"))
        .arg("--version")
        .run();
    assert_eq!(stdout(&mcp), "svode-mcp D --version\n");
    assert_eq!(layout.active().unwrap().dir, old.dir);

    assert!(matches!(
        take_desktop(&machine, &binaries, &payload),
        Ownership::Taken { previous: Some(_) }
    ));
    assert!(layout.active().unwrap().runs(svode_install::SERVER_BINARY));
}

#[test]
fn a_new_archive_without_the_server_leaves_the_active_runtime_alone() {
    let machine = Machine::new();
    assert!(machine.install(&machine.archive("A")).status.success());
    let before = machine.layout().active().unwrap();
    let archive = machine.archive("B");
    fs::remove_file(archive.join("bin").join(svode_install::SERVER_BINARY)).unwrap();
    let output = machine.install(&archive);
    assert!(!output.status.success());
    assert!(stderr(&output).contains(svode_install::SERVER_BINARY));
    assert_eq!(machine.layout().active().unwrap().dir, before.dir);
    assert_eq!(machine.svode(), "svode A --version\n");
}

#[test]
fn the_mcp_launcher_without_a_runtime_serves_the_reason_over_mcp() {
    let machine = Machine::new();
    let (binaries, payload) = machine.desktop("D");
    take_desktop(&machine, &binaries, &payload);
    fs::remove_dir_all(machine.home.join("Applications")).unwrap();
    let layout = machine.layout();
    // The client's plugin and skill stay loadable.
    assert_eq!(payload_marker(&layout), "D");

    let mut server = machine
        .command(&layout.launcher("svode-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .start();
    server
        .stdin
        .take()
        .unwrap()
        .write_all(
            concat!(
                r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#, "\n",
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, "\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#, "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_page","arguments":{}}}"#, "\n",
            )
            .as_bytes(),
        )
        .unwrap();
    let output = server.wait_with_output().unwrap();
    assert!(output.status.success());
    let responses = stdout(&output)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "svode");
    assert_eq!(
        responses[1]["result"]["tools"][0]["name"],
        "get_svode_guide"
    );
    let error = &responses[2]["result"]["structuredContent"]["error"];
    assert_eq!(error["code"], "RUNTIME_UNAVAILABLE");
    assert!(
        error["message"].as_str().unwrap().contains("no longer at"),
        "{error}"
    );
}

#[test]
fn launchers_without_any_installation_report_it() {
    let machine = Machine::new();
    let bin = machine.home.join(".svode/bin");
    fs::create_dir_all(&bin).unwrap();
    svode_testkit::write_executable(bin.join("svode"), fs::read(LAUNCHER).unwrap()).unwrap();
    let output = machine.command(&bin.join("svode")).output().unwrap();
    assert_eq!(output.status.code(), Some(69));
    assert!(
        stderr(&output).contains("the Svode runtime is not installed"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn uninstall_removes_only_the_standalone_installation() {
    // Inactive: the desktop app keeps its launchers and payload.
    let machine = Machine::new();
    assert!(machine.install(&machine.archive("A")).status.success());
    let (binaries, payload) = machine.desktop("D");
    take_desktop(&machine, &binaries, &payload);
    let output = machine.uninstall();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("stays the active runtime"),
        "{}",
        stdout(&output)
    );
    let layout = machine.layout();
    assert!(layout.standalone().is_none());
    assert_eq!(runtime_dirs(&layout), 1);
    assert_eq!(machine.svode(), "svode D --version\n");
    assert!(
        !fs::read_to_string(machine.home.join(".zshrc"))
            .unwrap()
            .contains(".svode")
    );

    // Active: the whole stable location and the PATH entry go; other files stay.
    let machine = Machine::new();
    fs::write(machine.home.join(".zshrc"), "alias ll='ls -l'\n").unwrap();
    assert!(machine.install(&machine.archive("A")).status.success());
    let output = machine.uninstall();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!machine.layout().root().exists());
    assert_eq!(
        fs::read_to_string(machine.home.join(".zshrc")).unwrap(),
        "alias ll='ls -l'\n"
    );
    assert!(machine.home.join("Downloads/svode-A/bin/svode").is_file());
}

#[test]
fn a_home_that_is_a_svode_project_is_refused() {
    let machine = Machine::new();
    fs::create_dir_all(machine.home.join(".svode")).unwrap();
    fs::write(machine.home.join(".svode/config.json"), "{}").unwrap();
    let output = machine.install(&machine.archive("A"));
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("STABLE_LOCATION_IS_PROJECT"),
        "{}",
        stderr(&output)
    );
    let (binaries, payload) = machine.desktop("D");
    let error = take_desktop_ownership(
        &machine.layout(),
        &DesktopRuntime {
            binaries: &binaries,
            payload: &payload,
            version: "0.0.8",
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "STABLE_LOCATION_IS_PROJECT");
    assert!(!machine.home.join(".svode/bin").exists());
}

/// Replaces `svode` of an unpacked archive with a script that logs its
/// arguments to `log` and answers like `svode integration --json`.
fn log_integration(archive: &Path, log: &Path, changed: bool) {
    svode_testkit::write_executable(
        archive.join("bin/svode"),
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\necho '{{\"schemaVersion\":1,\"ok\":true,\"changed\":{changed}}}'\n",
            log.display()
        ),
    )
    .unwrap();
}

#[test]
fn the_active_standalone_runtime_syncs_connections_after_install_and_disconnects_them_before_removal()
 {
    let machine = Machine::new();
    let log = machine.home.join("integration.log");
    let archive = machine.archive("A");
    log_integration(&archive, &log, true);

    let output = machine.install(&archive);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("Updated the connected agent clients"),
        "{}",
        stdout(&output)
    );
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "integration sync --json\n"
    );

    // Updating with nothing to change reports nothing about clients.
    let update = machine.archive("B");
    log_integration(&update, &log, false);
    let output = machine.install(&update);
    assert!(
        !stdout(&output).contains("agent clients"),
        "{}",
        stdout(&output)
    );

    let output = machine.uninstall();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "integration sync --json\nintegration sync --json\ndoctor --json\nintegration disconnect --json --all\n"
    );
    assert!(!machine.layout().root().exists());

    // With the desktop app active the standalone runtime touches no client.
    let machine = Machine::new();
    let log = machine.home.join("integration.log");
    let (binaries, payload) = machine.desktop("D");
    take_desktop(&machine, &binaries, &payload);
    let archive = machine.archive("A");
    log_integration(&archive, &log, true);
    assert!(machine.install(&archive).status.success());
    assert!(!log.exists());
}

/// The secrets file of the account in the device config directory of `home`.
fn secrets_file(home: &Path) -> PathBuf {
    let config = if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else {
        home.join(".config")
    };
    config.join("app.svode.desktop/secrets.json")
}

/// Replaces `svode` of an unpacked archive with a script whose `doctor`
/// reports the secrets file `file` as the active Secret store.
fn doctor_reports_file(archive: &Path, file: &Path) {
    svode_testkit::write_executable(
        archive.join("bin/svode"),
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  doctor) echo '{{\"schemaVersion\":1,\"ok\":true,\"doctor\":{{\"secrets\":{{\"store\":\"file\",\"file\":\"{}\"}}}}}}' ;;\n  *) echo '{{\"schemaVersion\":1,\"ok\":true,\"changed\":false}}' ;;\nesac\n",
            file.display()
        ),
    )
    .unwrap();
}

#[test]
fn install_update_and_uninstall_keep_the_secrets_file_and_uninstall_names_it() {
    let machine = Machine::new();
    let file = secrets_file(&machine.home);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, r#"{"version":1,"values":{}}"#).unwrap();
    let archive = machine.archive("A");
    doctor_reports_file(&archive, &file);
    assert!(machine.install(&archive).status.success());
    let update = machine.archive("B");
    doctor_reports_file(&update, &file);
    assert!(machine.install(&update).status.success());
    assert!(file.is_file());

    let output = machine.uninstall();
    assert!(output.status.success(), "{}", stderr(&output));
    let report = stdout(&output);
    assert!(
        report.contains(&format!(
            "The secrets file {} stays on this device",
            file.display()
        )),
        "{report}"
    );
    assert!(report.contains("delete it yourself"), "{report}");
    assert!(!machine.layout().root().exists());
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        r#"{"version":1,"values":{}}"#
    );

    // With the system password store active nothing is said about a file.
    let machine = Machine::new();
    assert!(machine.install(&machine.archive("A")).status.success());
    let output = machine.uninstall();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        !stdout(&output).contains("secrets file"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn streamed_install_requires_the_exact_read_only_consent_under_the_installation_lock() {
    use svode_install::host_inspection::consent_digest;

    let machine = Machine::new();
    let clean = machine.inspect_portable();
    let consent = consent_digest(&clean).unwrap();
    let archive = machine.archive("consent");
    let bytes = archive_bytes(&machine, &archive);
    let deliver = |consent: &str| stream_install(&machine, &bytes, consent);

    let wrong = deliver(&"0".repeat(64));
    assert!(!wrong.status.success());
    assert!(stderr(&wrong).contains("INSTALL_CONSENT_STALE"));
    assert_eq!(machine.inspect_portable(), clean);
    assert!(!machine.home.join(".zshrc").exists());

    let received = deliver(&consent);
    assert!(received.status.success(), "{}", stderr(&received));
    let installed = machine.inspect_portable();
    assert!(
        matches!(&installed.installation, HostInstallation::Installed { active, pending: None }
        if active.kind == RuntimeKind::Standalone && active.version == svode_install::VERSION)
    );
    let duplicate = deliver(&consent);
    assert!(!duplicate.status.success());
    assert_eq!(machine.inspect_portable(), installed);

    let approved = consent_digest(&installed).unwrap();
    let (binaries, payload) = machine.desktop("new-owner");
    take_desktop_ownership(
        &machine.layout(),
        &DesktopRuntime {
            binaries: &binaries,
            payload: &payload,
            version: svode_install::VERSION,
        },
    )
    .unwrap();
    let desktop = machine.inspect_portable();
    let rejected = deliver(&approved);
    assert!(!rejected.status.success());
    assert!(stderr(&rejected).contains("INSTALL_CONSENT_STALE"));
    assert_eq!(machine.inspect_portable(), desktop);
}

fn archive_bytes(machine: &Machine, archive: &Path) -> Vec<u8> {
    let tarball = machine.home.join("archive.tar.gz");
    let output = Command::new("/usr/bin/tar")
        .args(["-czf"])
        .arg(&tarball)
        .arg("-C")
        .arg(archive.parent().unwrap())
        .arg(archive.file_name().unwrap())
        .run();
    assert!(output.status.success(), "{}", stderr(&output));
    fs::read(&tarball).unwrap()
}

fn stream_install(machine: &Machine, bytes: &[u8], consent: &str) -> Output {
    use sha2::{Digest, Sha256};
    let sha = format!("{:x}", Sha256::digest(bytes));
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/install.sh");
    let mut child = machine
        .command(Path::new("/bin/sh"))
        .arg(&script)
        .args(["--delivered-stdin", &sha, consent])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .start();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn a_consented_stream_prepares_the_candidate_without_retiring_live_installation() {
    use svode_install::host_inspection::consent_digest;
    let machine = Machine::new();
    let layout = machine.layout();
    let old = machine.archive("old");
    install_standalone(&layout, &old, "0.0.7").unwrap();
    let executable = layout.active_binary(SERVER_BINARY).canonicalize().unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap() else {
        panic!("fixture must hold the live installation");
    };
    let before = machine.inspect_portable();
    let consent = consent_digest(&before).unwrap();
    let candidate = machine.archive("candidate");
    let sent = stream_install(&machine, &archive_bytes(&machine, &candidate), &consent);
    assert!(sent.status.success(), "{}", stderr(&sent));
    let pending = machine.inspect_portable();
    assert!(matches!(&pending.installation,
      HostInstallation::Installed { active, pending: Some(candidate) }
        if active.version == "0.0.7" && candidate.candidate.version == svode_install::VERSION));
    assert!(!layout.apply_idle_update().unwrap());
    assert_eq!(machine.inspect_portable(), pending);
    drop(lease);
    assert!(layout.apply_idle_update().unwrap());
    assert!(matches!(machine.inspect_portable().installation,
      HostInstallation::Installed { active, pending: None } if active.version == svode_install::VERSION));
}

/// Model the directory shape published by the previous installer. A bridge
/// already existed under its previous name; the runtime record is unchanged.
fn legacy_only(runtime: &svode_install::Runtime) {
    use svode_install::LEGACY_SERVER_BINARY;
    fs::remove_file(runtime.binary(LEGACY_SERVER_BINARY)).unwrap();
    fs::rename(
        runtime.binary(SERVER_BINARY),
        runtime.binary(LEGACY_SERVER_BINARY),
    )
    .unwrap();
}

fn assert_server_alias(runtime: &svode_install::Runtime) {
    use svode_install::LEGACY_SERVER_BINARY;
    let legacy = runtime.binary(LEGACY_SERVER_BINARY);
    assert_eq!(fs::read_link(&legacy).unwrap(), Path::new(SERVER_BINARY));
    assert_eq!(
        fs::canonicalize(&legacy).unwrap(),
        fs::canonicalize(runtime.binary(SERVER_BINARY)).unwrap()
    );
}

#[test]
fn migration_keeps_live_legacy_bundle_untouched_and_rolls_back_to_its_name() {
    use svode_install::LEGACY_SERVER_BINARY;
    use svode_install::host_inspection::consent_digest;
    let machine = Machine::new();
    let layout = machine.layout();
    install_standalone(&layout, &machine.archive("legacy"), svode_install::VERSION).unwrap();
    let old = layout.active().unwrap();
    assert_server_alias(&old);
    legacy_only(&old);
    let old_manifest = fs::read(old.dir.join("runtime.json")).unwrap();
    let executable = old.binary(LEGACY_SERVER_BINARY);
    assert_eq!(
        layout.active_server_binary(),
        layout.active_binary(LEGACY_SERVER_BINARY)
    );
    let report = machine.inspect_portable();
    assert_eq!(report, machine.inspect_host());
    assert!(
        matches!(&report.installation, HostInstallation::Installed { active, pending: None } if active.ssh_bridge)
    );

    let ServingBundle::Installed(lease) = layout
        .serving_bundle(&executable.canonicalize().unwrap(), None)
        .unwrap()
    else {
        panic!("legacy-only runtime must hold the existing installation lease");
    };
    let candidate = machine.archive("canonical");
    let sent = stream_install(
        &machine,
        &archive_bytes(&machine, &candidate),
        &consent_digest(&report).unwrap(),
    );
    assert!(sent.status.success(), "{}", stderr(&sent));
    assert_eq!(layout.active().unwrap().dir, old.dir);
    assert_eq!(
        fs::read(old.dir.join("runtime.json")).unwrap(),
        old_manifest
    );
    assert!(!old.binary(SERVER_BINARY).exists());
    assert!(executable.is_file());
    assert!(!layout.apply_idle_update().unwrap());
    assert_eq!(machine.inspect_portable(), machine.inspect_host());

    let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
    let (transaction, handoff, launched) = layout.publish_restart(&id, lease).unwrap();
    let active = layout.active().unwrap();
    assert_eq!(launched, active.binary(SERVER_BINARY));
    assert_server_alias(&active);
    // An old-serving updater and an old permanent service still resolve
    // their previous executable name through the atomically switched link.
    let alias = machine
        .command(&layout.active_binary(LEGACY_SERVER_BINARY))
        .arg("--version")
        .run();
    assert_eq!(stdout(&alias), "svode-server canonical --version\n");
    drop((transaction, handoff));
    assert_eq!(
        layout
            .cancel_restart(&id, "fixture activation failure")
            .unwrap(),
        Some(executable.clone())
    );
    assert_eq!(layout.active().unwrap().dir, old.dir);
    assert_eq!(
        layout.active_server_binary(),
        layout.active_binary(LEGACY_SERVER_BINARY)
    );
    assert_eq!(
        fs::read(old.dir.join("runtime.json")).unwrap(),
        old_manifest
    );
    assert_eq!(machine.inspect_portable(), machine.inspect_host());

    install_standalone(&layout, &candidate, svode_install::VERSION).unwrap();
    let active = layout.active().unwrap();
    assert_ne!(active.dir, old.dir);
    assert_server_alias(&active);
    assert_eq!(runtime_dirs(&layout), 1);
    assert_eq!(machine.svode(), "svode canonical --version\n");
}

#[test]
fn same_version_desktop_takeover_migrates_legacy_links_to_a_new_directory() {
    use svode_install::LEGACY_SERVER_BINARY;
    let machine = Machine::new();
    let layout = machine.layout();
    let (binaries, payload) = machine.desktop("desktop");
    take_desktop(&machine, &binaries, &payload);
    let old = layout.active().unwrap();
    legacy_only(&old);
    // A previous Desktop linked the legacy filename in its app bundle.
    let legacy_source = binaries.join(LEGACY_SERVER_BINARY);
    fs::rename(binaries.join(SERVER_BINARY), &legacy_source).unwrap();
    fs::remove_file(old.binary(LEGACY_SERVER_BINARY)).unwrap();
    symlink(&legacy_source, old.binary(LEGACY_SERVER_BINARY)).unwrap();
    let before = machine.inspect_portable();
    assert_eq!(machine.inspect_host(), before);
    assert!(
        matches!(before.installation, HostInstallation::Installed { active, .. } if active.kind == RuntimeKind::Desktop)
    );
    // Simulate replacement of the Desktop bundle, including removal of
    // the previous filename, before take_over runs.
    fs::remove_file(legacy_source).unwrap();
    assert!(!old.runs_server());
    svode_testkit::write_executable(binaries.join(SERVER_BINARY), "#!/bin/sh\necho new-server\n")
        .unwrap();
    assert!(matches!(
        take_desktop(&machine, &binaries, &payload),
        Ownership::Taken { .. }
    ));
    let active = layout.active().unwrap();
    assert_ne!(active.dir, old.dir);
    assert_eq!(active.record, old.record);
    assert_server_alias(&active);
    assert_eq!(
        fs::read_link(active.binary(SERVER_BINARY)).unwrap(),
        binaries.join(SERVER_BINARY)
    );
    assert_eq!(
        take_desktop(&machine, &binaries, &payload),
        Ownership::Unchanged
    );
}

#[test]
fn a_legacy_pending_candidate_can_be_published_by_the_new_installer() {
    use svode_install::LEGACY_SERVER_BINARY;
    let machine = Machine::new();
    let layout = machine.layout();
    install_standalone(&layout, &machine.archive("A"), "1.0.0").unwrap();
    legacy_only(&layout.active().unwrap());
    let ServingBundle::Installed(lease) = layout
        .serving_bundle(&layout.active_server_binary().canonicalize().unwrap(), None)
        .unwrap()
    else {
        panic!("legacy lease required");
    };
    install_standalone(&layout, &machine.archive("B"), "1.1.0").unwrap();
    let pending = layout.install_status().unwrap().pending.unwrap();
    let candidate = layout.root().join("runtimes").join(&pending.id).join("bin");
    fs::remove_file(candidate.join(LEGACY_SERVER_BINARY)).unwrap();
    fs::rename(
        candidate.join(SERVER_BINARY),
        candidate.join(LEGACY_SERVER_BINARY),
    )
    .unwrap();
    assert_eq!(machine.inspect_host(), machine.inspect_portable());
    let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
    let (transaction, handoff, executable) = layout.publish_restart(&id, lease).unwrap();
    assert_eq!(executable, candidate.join(LEGACY_SERVER_BINARY));
    drop((transaction, handoff));
    layout.finish_restart(&id).unwrap();
    assert_eq!(
        layout.active_server_binary(),
        layout.active_binary(LEGACY_SERVER_BINARY)
    );
    assert_eq!(machine.svode(), "svode B --version\n");
}

#[test]
fn broken_canonical_server_is_not_hidden_by_a_working_legacy_file() {
    use svode_install::LEGACY_SERVER_BINARY;
    let machine = Machine::new();
    let layout = machine.layout();
    install_standalone(&layout, &machine.archive("A"), "1.0.0").unwrap();
    let active = layout.active().unwrap();
    legacy_only(&active);
    let canonical = active.binary(SERVER_BINARY);
    symlink("missing-server", &canonical).unwrap();
    assert_eq!(active.server_binary(), canonical);
    assert!(!active.runs_server());
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Unknown { .. }
    ));
    assert_eq!(machine.inspect_portable(), machine.inspect_host());

    fs::remove_file(&canonical).unwrap();
    fs::write(&canonical, "not executable").unwrap();
    assert_eq!(active.server_binary(), canonical);
    assert!(matches!(
        machine.inspect_host().installation,
        HostInstallation::Unknown { .. }
    ));
    assert_eq!(machine.inspect_portable(), machine.inspect_host());

    // A legacy-only source is not a new canonical archive.
    let archive = machine.archive("B");
    fs::rename(
        archive.join("bin").join(SERVER_BINARY),
        archive.join("bin").join(LEGACY_SERVER_BINARY),
    )
    .unwrap();
    assert!(install_standalone(&layout, &archive, "1.1.0").is_err());
    assert_eq!(layout.active().unwrap().dir, active.dir);
}

fn prepare_image(
    layout: &Layout,
    binaries: &Path,
    payload: &Path,
) -> Result<Ownership, svode_install::InstallError> {
    svode_install::prepare_immutable_desktop_ownership(
        layout,
        &DesktopRuntime {
            binaries,
            payload,
            version: "1.0.0",
        },
    )
}

fn assert_image(runtime: &svode_install::Runtime, files: &[Vec<u8>], payload: &str) {
    for (name, bytes) in svode_install::RUNTIME_BINARIES.into_iter().zip(files) {
        let path = runtime.binary(name);
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(&fs::read(path).unwrap(), bytes, "{name}");
    }
    let alias = runtime.binary(svode_install::LEGACY_SERVER_BINARY);
    assert_eq!(fs::read_link(&alias).unwrap(), Path::new(SERVER_BINARY));
    assert_eq!(
        alias.canonicalize().unwrap(),
        runtime.server_binary().canonicalize().unwrap()
    );
    assert_eq!(
        fs::read_to_string(
            runtime
                .dir
                .join(svode_install::PAYLOAD)
                .join("skills/svode/SKILL.md")
        )
        .unwrap(),
        payload
    );
}

fn companion_bytes(bin: &Path) -> Vec<Vec<u8>> {
    svode_install::RUNTIME_BINARIES
        .into_iter()
        .map(|name| fs::read(bin.join(name)).unwrap())
        .collect()
}

fn replace_package_at_same_path(bin: &Path, new_bin: &Path) {
    let app = bin.parent().unwrap().parent().unwrap();
    let next = new_bin.parent().unwrap().parent().unwrap();
    let retired = app.with_file_name("obsolete-fixture.app");
    fs::rename(app, &retired).unwrap();
    fs::rename(next, app).unwrap();
    fs::remove_dir_all(retired).unwrap();
}

/// Existing selections and copied metadata must remain exactly as they
/// were before legacy preparation, including the linked Desktop binaries.
#[derive(Debug, PartialEq, Eq)]
struct LegacySelection {
    selections: [PathBuf; 2],
    records: [Vec<u8>; 2],
    linked_binaries: Vec<PathBuf>,
    images: [Vec<Vec<u8>>; 2],
    payloads: [Vec<u8>; 2],
    launchers: Vec<Vec<u8>>,
}

fn legacy_selection(layout: &Layout) -> LegacySelection {
    let current = layout.active().unwrap();
    let standby = layout.standalone().unwrap();
    let read = |path: &Path, name: &str| fs::read(path.join(name)).unwrap();
    LegacySelection {
        selections: ["current", "standalone"]
            .map(|name| fs::read_link(layout.root().join(name)).unwrap()),
        records: [&current, &standby].map(|runtime| read(&runtime.dir, "runtime.json")),
        linked_binaries: svode_install::RUNTIME_BINARIES
            .map(|name| fs::read_link(current.binary(name)).unwrap())
            .to_vec(),
        images: [&current, &standby].map(|runtime| companion_bytes(&runtime.dir.join("bin"))),
        payloads: [&current, &standby].map(|runtime| {
            read(
                &runtime.dir.join(svode_install::PAYLOAD),
                "skills/svode/SKILL.md",
            )
        }),
        launchers: svode_install::LAUNCHERS
            .map(|name| fs::read(layout.launcher(name)).unwrap())
            .to_vec(),
    }
}

struct LegacyCandidateFixture {
    machine: Machine,
    layout: Layout,
    bin: PathBuf,
    payload: PathBuf,
    binding: LegacyTransitionBinding,
    inventory: LegacyRetiredInventory,
    rollback: PathBuf,
    old: LegacySelection,
}

impl LegacyCandidateFixture {
    fn new() -> Self {
        let machine = Machine::new();
        let layout = machine.layout();
        install_standalone(&layout, &machine.archive("standby"), "0.0.8").unwrap();
        let (old_bin, old_payload) = machine.desktop("legacy");
        take_desktop(&machine, &old_bin, &old_payload);
        // These tests start with the prepared, trusted legacy namespace;
        // they do not exercise normalization of historical group-write
        // permissions. Make its required modes independent of host umask.
        for path in [machine.home.as_path(), layout.root()] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::set_permissions(
            layout.root().join("runtimes"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert!(layout.active().unwrap().binary("svode").is_symlink());
        let old = legacy_selection(&layout);
        let (bin, payload) = machine.desktop("candidate");
        // The immutable image binding includes file modes. Its source
        // must be a trusted candidate, not group-writable fixture files
        // accidentally produced by the ambient runner umask.
        for name in [".claude-plugin/plugin.json", "skills/svode/SKILL.md"] {
            fs::set_permissions(payload.join(name), fs::Permissions::from_mode(0o644)).unwrap();
        }
        let binding = LegacyTransitionBinding {
            legacy_source_sha256: "a".repeat(64),
            candidate_content_sha256: DesktopRuntime {
                binaries: &bin,
                payload: &payload,
                version: "0.0.8",
            }
            .immutable_image_sha256()
            .unwrap(),
            host_identity_sha256: "c".repeat(64),
            account_identity_sha256: "d".repeat(64),
        };
        let rollback = machine.home.join("kept-legacy-rollback");
        fs::write(&rollback, "kept legacy rollback bytes").unwrap();
        let inventory = LegacyRetiredInventory {
            topology_sha256: "e".repeat(64),
            rollback_sha256: {
                use sha2::{Digest, Sha256};
                format!("{:x}", Sha256::digest(fs::read(&rollback).unwrap()))
            },
        };
        Self {
            machine,
            layout,
            bin,
            payload,
            binding,
            inventory,
            rollback,
            old,
        }
    }

    fn desktop(&self) -> DesktopRuntime<'_> {
        DesktopRuntime {
            binaries: &self.bin,
            payload: &self.payload,
            version: "0.0.8",
        }
    }

    fn begin(&self) {
        assert_eq!(
            self.layout
                .begin_legacy_transition(&self.binding, &self.inventory)
                .unwrap(),
            LegacyTransitionProgress::Retiring
        );
    }

    fn stage(&self) -> Result<svode_install::Runtime, svode_install::InstallError> {
        self.layout
            .prepare_legacy_candidate(&self.binding, &self.inventory, &self.desktop())
    }

    fn journal(&self) -> PathBuf {
        self.layout.root().join("pending-install.json")
    }

    fn assert_unpublished_selection(&self) {
        assert_eq!(legacy_selection(&self.layout), self.old);
        assert_eq!(
            fs::read(&self.rollback).unwrap(),
            b"kept legacy rollback bytes"
        );
    }

    fn assert_unpublished(&self) {
        self.assert_unpublished_selection();
        // Unpublished source bytes remain intact, but a legacy pending
        // journal already fences ordinary launcher admission.
        let output = self
            .machine
            .command(&self.layout.launcher("svode"))
            .arg("--version")
            .run();
        assert!(!output.status.success());
        assert!(stderr(&output).contains("INSTALL_LEGACY_TRANSITION_PENDING"));
    }
}

#[test]
fn legacy_candidate_binds_a_complete_unpublished_generation_and_repeats_exactly() {
    let fixture = LegacyCandidateFixture::new();
    fixture.begin();
    let count = runtime_dirs(&fixture.layout);
    let candidate = fixture.stage().unwrap();
    assert_image(&candidate, &companion_bytes(&fixture.bin), "candidate");
    assert_eq!(runtime_dirs(&fixture.layout), count + 1);
    fixture.assert_unpublished();
    let raw = fs::read(fixture.journal()).unwrap();
    let journal: Value = serde_json::from_slice(&raw).unwrap();
    let binding = &journal["legacy_transition"]["candidate"];
    assert_eq!(
        binding["id"],
        candidate.dir.file_name().unwrap().to_str().unwrap()
    );
    assert_eq!(binding["binaries"], fixture.bin.to_str().unwrap());
    assert_eq!(binding["payload"], fixture.payload.to_str().unwrap());
    assert_eq!(binding["version"], "0.0.8");
    assert_eq!(journal["legacy_transition"]["progress"], "retiring");
    // The original start/resume path must preserve the staged binding.
    fixture.begin();
    assert_eq!(fs::read(fixture.journal()).unwrap(), raw);
    let reopened = Layout::at(fixture.layout.root().to_owned());
    let repeated = reopened
        .prepare_legacy_candidate(&fixture.binding, &fixture.inventory, &fixture.desktop())
        .unwrap();
    assert_eq!(repeated.dir, candidate.dir);
    assert_eq!(fs::read(fixture.journal()).unwrap(), raw);
    assert_eq!(runtime_dirs(&fixture.layout), count + 1);
    // The legacy record still cannot make either candidate or old runtime a
    // newly admitted serving installation or ordinary pending update.
    assert_eq!(
        reopened
            .serving_bundle(&candidate.server_binary().canonicalize().unwrap(), None)
            .err()
            .unwrap()
            .code,
        "INSTALL_LEGACY_TRANSITION_PENDING"
    );
    assert!(reopened.apply_idle_update().is_err());
    assert_eq!(
        fixture.machine.inspect_host(),
        fixture.machine.inspect_portable()
    );
    fixture.assert_unpublished();

    // Synthetic progress still preserves the candidate binding, but a
    // recorded topology cannot be used to start another preparation.
    reopened
        .record_legacy_retired_topology(&fixture.binding, &fixture.inventory)
        .unwrap();
    let retired = fs::read(fixture.journal()).unwrap();
    let retired_record: Value = serde_json::from_slice(&retired).unwrap();
    assert_eq!(
        retired_record["legacy_transition"]["candidate"],
        journal["legacy_transition"]["candidate"]
    );
    assert!(fixture.stage().is_err());
    assert_eq!(fs::read(fixture.journal()).unwrap(), retired);
    assert_eq!(runtime_dirs(&fixture.layout), count + 1);
    fixture.assert_unpublished();
}

#[test]
fn legacy_candidate_does_not_adopt_a_complete_orphan_after_unbound_interruption() {
    let fixture = LegacyCandidateFixture::new();
    fixture.begin();
    let unbound = fs::read(fixture.journal()).unwrap();
    let first = fixture.stage().unwrap();
    let count = runtime_dirs(&fixture.layout);
    // Model an interruption after the complete generation exists but before
    // the new pending record is renamed. Only the original intent survived.
    fs::write(fixture.journal(), unbound).unwrap();
    let second = fixture.stage().unwrap();
    assert_ne!(first.dir, second.dir);
    assert_image(&first, &companion_bytes(&fixture.bin), "candidate");
    assert_image(&second, &companion_bytes(&fixture.bin), "candidate");
    assert_eq!(runtime_dirs(&fixture.layout), count + 1);
    let journal: Value = serde_json::from_slice(&fs::read(fixture.journal()).unwrap()).unwrap();
    assert_eq!(
        journal["legacy_transition"]["candidate"]["id"],
        second.dir.file_name().unwrap().to_str().unwrap()
    );
    fixture.assert_unpublished();
}

#[test]
fn legacy_candidate_refuses_missing_unknown_conflicting_or_retired_intents() {
    let fixture = LegacyCandidateFixture::new();
    let count = runtime_dirs(&fixture.layout);
    assert!(fixture.stage().is_err());
    assert!(!fixture.journal().exists());
    // A real ordinary pending Desktop takeover is distinct from legacy
    // intent even when it is now idle.
    let executable = fixture
        .layout
        .active_server_binary()
        .canonicalize()
        .unwrap();
    let ServingBundle::Installed(lease) = fixture.layout.serving_bundle(&executable, None).unwrap()
    else {
        panic!("expected current fixture lease");
    };
    assert!(matches!(
        take_desktop_ownership(&fixture.layout, &fixture.desktop()).unwrap(),
        Ownership::Pending { .. }
    ));
    drop(lease);
    let ordinary = fs::read(fixture.journal()).unwrap();
    let pending_count = runtime_dirs(&fixture.layout);
    assert!(fixture.stage().is_err());
    assert_eq!(fs::read(fixture.journal()).unwrap(), ordinary);
    assert_eq!(runtime_dirs(&fixture.layout), pending_count);
    fixture.assert_unpublished_selection();
    assert_eq!(fixture.machine.svode(), "svode legacy --version\n");

    let fixture = LegacyCandidateFixture::new();
    fixture.begin();
    let initial = fs::read(fixture.journal()).unwrap();
    let mut wrong = fixture.binding.clone();
    wrong.legacy_source_sha256 = "f".repeat(64);
    assert!(
        fixture
            .layout
            .prepare_legacy_candidate(&wrong, &fixture.inventory, &fixture.desktop())
            .is_err()
    );
    let mut changed_inventory = fixture.inventory.clone();
    changed_inventory.rollback_sha256 = "0".repeat(64);
    assert!(
        fixture
            .layout
            .prepare_legacy_candidate(&fixture.binding, &changed_inventory, &fixture.desktop())
            .is_err()
    );
    assert_eq!(fs::read(fixture.journal()).unwrap(), initial);
    assert_eq!(runtime_dirs(&fixture.layout), count);

    // Old prepared journal progress is not candidate or activation proof.
    fixture
        .layout
        .record_legacy_retired_topology(&fixture.binding, &fixture.inventory)
        .unwrap();
    let retired = fs::read(fixture.journal()).unwrap();
    assert!(fixture.stage().is_err());
    assert_eq!(fs::read(fixture.journal()).unwrap(), retired);
    assert_eq!(runtime_dirs(&fixture.layout), count);
    fixture.assert_unpublished();
}

#[test]
fn legacy_candidate_refuses_source_changes_and_never_rebinds_a_changed_image() {
    let fixture = LegacyCandidateFixture::new();
    fixture.begin();
    let initial = fs::read(fixture.journal()).unwrap();
    let count = runtime_dirs(&fixture.layout);
    let source = fixture.bin.join("svode-mcp");
    let bytes = fs::read(&source).unwrap();
    fs::remove_file(&source).unwrap();
    assert!(fixture.stage().is_err());
    assert_eq!(fs::read(fixture.journal()).unwrap(), initial);
    assert_eq!(runtime_dirs(&fixture.layout), count);
    svode_testkit::write_executable(&source, b"changed source bytes").unwrap();
    assert!(fixture.stage().is_err());
    assert_eq!(fs::read(fixture.journal()).unwrap(), initial);
    assert_eq!(runtime_dirs(&fixture.layout), count);
    svode_testkit::write_executable(&source, &bytes).unwrap();
    let staged = fixture.stage().unwrap();
    let bound = fs::read(fixture.journal()).unwrap();
    let (other_bin, other_payload) = fixture.machine.desktop("other");
    for name in svode_install::RUNTIME_BINARIES {
        fs::copy(fixture.bin.join(name), other_bin.join(name)).unwrap();
    }
    for name in [".claude-plugin/plugin.json", "skills/svode/SKILL.md"] {
        fs::copy(fixture.payload.join(name), other_payload.join(name)).unwrap();
    }
    let identical_elsewhere = DesktopRuntime {
        binaries: &other_bin,
        payload: &other_payload,
        version: "0.0.8",
    };
    assert_eq!(
        identical_elsewhere.immutable_image_sha256().unwrap(),
        fixture.binding.candidate_content_sha256
    );
    for changed in [
        identical_elsewhere,
        DesktopRuntime {
            version: "0.1.0",
            ..fixture.desktop()
        },
        DesktopRuntime {
            payload: &other_payload,
            ..fixture.desktop()
        },
    ] {
        assert!(
            fixture
                .layout
                .prepare_legacy_candidate(&fixture.binding, &fixture.inventory, &changed)
                .is_err()
        );
    }
    svode_testkit::write_executable(&source, b"same version changed bytes").unwrap();
    assert!(fixture.stage().is_err());
    assert_eq!(fs::read(fixture.journal()).unwrap(), bound);
    assert_eq!(runtime_dirs(&fixture.layout), count + 1);
    assert!(staged.dir.exists());
    fixture.assert_unpublished();
}

#[test]
fn legacy_candidate_refuses_tampered_missing_or_reselected_generations() {
    let fixture = LegacyCandidateFixture::new();
    fixture.begin();
    let candidate = fixture.stage().unwrap();
    let bound = fs::read(fixture.journal()).unwrap();
    let count = runtime_dirs(&fixture.layout);
    // Shape, image bytes, version/origin record and alias must all remain
    // exact; a damaged candidate cannot silently be repaired by staging a
    // different generation while the same journal names it.
    let binary = candidate.binary("svode");
    let bytes = fs::read(&binary).unwrap();
    svode_testkit::write_executable(&binary, b"tampered bytes").unwrap();
    assert!(fixture.stage().is_err());
    svode_testkit::write_executable(&binary, bytes).unwrap();
    let record = candidate.dir.join("runtime.json");
    let bytes = fs::read(&record).unwrap();
    let mut changed: Value = serde_json::from_slice(&bytes).unwrap();
    changed["extra"] = "tampered metadata".into();
    fs::write(&record, serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(fixture.stage().is_err());
    fs::write(&record, bytes).unwrap();
    let extra = candidate.dir.join("bin/extra");
    fs::write(&extra, "unrecognized file").unwrap();
    assert!(fixture.stage().is_err());
    fs::remove_file(&extra).unwrap();
    let alias = candidate.binary(svode_install::LEGACY_SERVER_BINARY);
    fs::remove_file(&alias).unwrap();
    symlink("svode", &alias).unwrap();
    assert!(fixture.stage().is_err());
    fs::remove_file(&alias).unwrap();
    symlink(SERVER_BINARY, &alias).unwrap();

    // A previously unselected generation is not a valid staging result if
    // some other component already changed the stable namespace to name it.
    for selection in ["current", "standalone"] {
        let link = fixture.layout.root().join(selection);
        let old = fs::read_link(&link).unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&candidate.dir, &link).unwrap();
        assert!(fixture.stage().is_err());
        assert_eq!(fs::read_link(&link).unwrap(), candidate.dir);
        fs::remove_file(&link).unwrap();
        symlink(old, &link).unwrap();
    }
    assert_eq!(fixture.stage().unwrap().dir, candidate.dir);
    assert_eq!(fs::read(fixture.journal()).unwrap(), bound);
    assert_eq!(runtime_dirs(&fixture.layout), count);

    fs::remove_dir_all(&candidate.dir).unwrap();
    assert!(fixture.stage().is_err());
    assert_eq!(fs::read(fixture.journal()).unwrap(), bound);
    assert_eq!(runtime_dirs(&fixture.layout), count - 1);
    fixture.assert_unpublished();
}

#[test]
fn legacy_candidate_creates_owned_directories_under_group_writable_umask() {
    const CHILD: &str = "SVODE_TEST_LEGACY_CANDIDATE_UMASK";
    if let Some(root) = std::env::var_os(CHILD) {
        // This isolated child explicitly starts under umask 0002, without
        // changing the parent test runner or the trusted fixture's modes.
        let layout = Layout::at(root);
        let binding: LegacyTransitionBinding =
            serde_json::from_str(&std::env::var("SVODE_TEST_LEGACY_BINDING").unwrap()).unwrap();
        let inventory: LegacyRetiredInventory =
            serde_json::from_str(&std::env::var("SVODE_TEST_LEGACY_INVENTORY").unwrap()).unwrap();
        let binaries = PathBuf::from(std::env::var_os("SVODE_TEST_LEGACY_BIN").unwrap());
        let payload = PathBuf::from(std::env::var_os("SVODE_TEST_LEGACY_PAYLOAD").unwrap());
        let candidate = layout
            .prepare_legacy_candidate(
                &binding,
                &inventory,
                &DesktopRuntime {
                    binaries: &binaries,
                    payload: &payload,
                    version: "0.0.8",
                },
            )
            .unwrap();
        for name in [
            "",
            "bin",
            "plugins",
            "plugins/svode",
            "plugins/svode/.claude-plugin",
            "plugins/svode/skills",
            "plugins/svode/skills/svode",
            "runtime.json",
        ] {
            let path = candidate.dir.join(name);
            assert_eq!(
                fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o022,
                0,
                "{}",
                path.display()
            );
        }
        return;
    }
    let fixture = LegacyCandidateFixture::new();
    fixture.begin();
    let count = runtime_dirs(&fixture.layout);
    let result = Command::new("/bin/sh")
        .args(["-c", "umask 0002; exec \"$@\"", "legacy-candidate-umask"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "legacy_candidate_creates_owned_directories_under_group_writable_umask",
            "--nocapture",
        ])
        .env(CHILD, fixture.layout.root())
        .env(
            "SVODE_TEST_LEGACY_BINDING",
            serde_json::to_string(&fixture.binding).unwrap(),
        )
        .env(
            "SVODE_TEST_LEGACY_INVENTORY",
            serde_json::to_string(&fixture.inventory).unwrap(),
        )
        .env("SVODE_TEST_LEGACY_BIN", &fixture.bin)
        .env("SVODE_TEST_LEGACY_PAYLOAD", &fixture.payload)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        stdout(&result),
        stderr(&result)
    );
    let candidate = fixture.stage().unwrap();
    assert_image(&candidate, &companion_bytes(&fixture.bin), "candidate");
    assert_eq!(runtime_dirs(&fixture.layout), count + 1);
    fixture.assert_unpublished();
}

#[test]
fn legacy_candidate_never_stages_through_a_substituted_runtime_parent() {
    let fixture = LegacyCandidateFixture::new();
    fixture.begin();
    let initial = fs::read(fixture.journal()).unwrap();
    let path = fixture.layout.root().join("runtimes");
    let original_mode = fs::metadata(&path).unwrap().permissions();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(fixture.stage().is_err());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o775
    );
    assert_eq!(fs::read(fixture.journal()).unwrap(), initial);
    fs::set_permissions(&path, original_mode).unwrap();
    let moved = fixture.machine.home.join("unrecognized-runtime-namespace");
    fs::rename(&path, &moved).unwrap();
    symlink(&moved, &path).unwrap();
    let count = fs::read_dir(&moved).unwrap().count();
    assert!(fixture.stage().is_err());
    assert_eq!(fs::read_dir(&moved).unwrap().count(), count);
    assert_eq!(fs::read(fixture.journal()).unwrap(), initial);
    // The guard does not attempt to repair or retire the substituted path.
    assert_eq!(fs::read_link(&path).unwrap(), moved);
    fs::remove_file(&path).unwrap();
    fs::rename(&moved, &path).unwrap();
    fixture.assert_unpublished();
}

#[test]
fn immutable_desktop_same_path_same_version_replacement_retains_exact_leased_image() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    let files_a = companion_bytes(&bin);
    assert!(matches!(
        prepare_image(&layout, &bin, &payload).unwrap(),
        Ownership::Taken { previous: None }
    ));
    let a = layout.active().unwrap();
    assert_eq!(
        prepare_image(&layout, &bin, &payload).unwrap(),
        Ownership::Unchanged
    );
    assert_eq!(runtime_dirs(&layout), 1);
    assert_eq!(a.record.binaries.as_deref(), Some(bin.as_path()));
    assert_image(&a, &files_a, "A");
    // Old/public readers still understand the record, independently of the
    // content identity the new preparation stores alongside those fields.
    let raw = fs::read(a.dir.join("runtime.json")).unwrap();
    let old_reader: svode_install::RuntimeRecord = serde_json::from_slice(&raw).unwrap();
    assert_eq!(old_reader, a.record);
    let raw: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(raw["imageSha256"].as_str().unwrap().len(), 64);
    assert_eq!(machine.inspect_host(), machine.inspect_portable());

    let executable = a.server_binary().canonicalize().unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap() else {
        panic!("leased immutable image")
    };
    let (b_bin, _) = machine.desktop("B");
    let files_b = companion_bytes(&b_bin);
    replace_package_at_same_path(&bin, &b_bin);
    assert_eq!(machine.svode(), "svode A --version\n");
    assert_eq!(
        prepare_image(&layout, &bin, &payload).unwrap(),
        Ownership::Pending {
            active: a.record.clone()
        }
    );
    let pending = layout.install_status().unwrap().pending.unwrap();
    assert_eq!(pending.candidate.version, a.record.version);
    assert_ne!(pending.id, a.dir.file_name().unwrap().to_str().unwrap());
    assert_image(&layout.active().unwrap(), &files_a, "A");
    assert!(!layout.apply_idle_update().unwrap());
    assert!(
        layout
            .reserve_restart(|_| panic!("work retained"), || true)
            .unwrap()
            .is_none()
    );

    // A subsequent package replacement cannot mutate either copied image.
    let (c_bin, _) = machine.desktop("C");
    replace_package_at_same_path(&bin, &c_bin);
    let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
    assert_eq!(id, pending.id);
    let (transaction, handoff, candidate) = layout.publish_restart(&id, lease).unwrap();
    drop(transaction);
    assert_eq!(
        candidate.canonicalize().unwrap(),
        layout
            .active()
            .unwrap()
            .server_binary()
            .canonicalize()
            .unwrap()
    );
    assert_eq!(machine.svode(), "svode B --version\n");
    assert_image(&layout.active().unwrap(), &files_b, "B");
    assert_image(&a, &files_a, "A");
    layout.finish_restart(&id).unwrap();
    drop(handoff);
    assert!(!a.dir.exists());
}

#[test]
fn immutable_desktop_restores_exact_old_image_after_failed_and_interrupted_restart() {
    for interrupted in [false, true] {
        let machine = Machine::new();
        let layout = machine.layout();
        let (bin, payload) = machine.desktop("A");
        // A distinct launcher byte image, not a change to selection policy.
        let launcher_a = b"#!/bin/sh\nexec \"$HOME/.svode/current/bin/svode\" \"$@\"\n# A\n";
        let launcher_b = b"#!/bin/sh\nexec \"$HOME/.svode/current/bin/svode\" \"$@\"\n# B\n";
        svode_testkit::write_executable(bin.join("svode-launcher"), launcher_a).unwrap();
        let files_a = companion_bytes(&bin);
        prepare_image(&layout, &bin, &payload).unwrap();
        let a = layout.active().unwrap();
        let executable = a.server_binary().canonicalize().unwrap();
        let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap()
        else {
            panic!("leased immutable image")
        };
        let (b_bin, _) = machine.desktop("B");
        svode_testkit::write_executable(b_bin.join("svode-launcher"), launcher_b).unwrap();
        replace_package_at_same_path(&bin, &b_bin);
        prepare_image(&layout, &bin, &payload).unwrap();
        let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
        let (transaction, handoff, _) = layout.publish_restart(&id, lease).unwrap();
        drop(transaction);
        assert_eq!(fs::read(layout.launcher("svode")).unwrap(), launcher_b);
        drop(handoff);
        if interrupted {
            assert!(
                layout
                    .install_status()
                    .unwrap()
                    .pending
                    .unwrap()
                    .error
                    .is_some()
            );
        } else {
            assert_eq!(
                layout
                    .cancel_restart(&id, "fixture startup failed")
                    .unwrap()
                    .unwrap()
                    .canonicalize()
                    .unwrap(),
                executable
            );
        }
        assert_eq!(layout.active().unwrap().dir, a.dir);
        assert_image(&layout.active().unwrap(), &files_a, "A");
        for name in svode_install::LAUNCHERS {
            assert_eq!(fs::read(layout.launcher(name)).unwrap(), launcher_a);
        }
        assert_eq!(machine.svode(), "svode A --version\n");
    }
}

#[test]
fn immutable_desktop_compares_every_companion_payload_and_origin() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    prepare_image(&layout, &bin, &payload).unwrap();
    let mut previous = layout.active().unwrap().dir;
    for name in [
        "svode",
        "svode-mcp",
        "svode-lfs",
        "svode-launcher",
        SERVER_BINARY,
    ] {
        // Preserve executable behavior but change the exact bytes of one
        // companion. The launcher is replaced by a distinct valid fixture.
        let path = bin.join(name);
        let bytes = if name == "svode-launcher" {
            b"#!/bin/sh\nexit 0\n".to_vec()
        } else {
            let mut bytes = fs::read(&path).unwrap();
            bytes.extend_from_slice(b"# content changed\n");
            bytes
        };
        svode_testkit::write_executable(path, bytes).unwrap();
        assert!(
            matches!(
                prepare_image(&layout, &bin, &payload).unwrap(),
                Ownership::Taken { .. }
            ),
            "{name}"
        );
        let active = layout.active().unwrap().dir;
        assert_ne!(active, previous);
        previous = active;
        assert_eq!(
            prepare_image(&layout, &bin, &payload).unwrap(),
            Ownership::Unchanged
        );
    }
    let file = payload.join("skills/svode/additional.md");
    fs::write(&file, "new payload bytes").unwrap();
    assert!(matches!(
        prepare_image(&layout, &bin, &payload).unwrap(),
        Ownership::Taken { .. }
    ));
    let after_add = layout.active().unwrap().dir;
    fs::remove_file(file).unwrap();
    assert!(matches!(
        prepare_image(&layout, &bin, &payload).unwrap(),
        Ownership::Taken { .. }
    ));
    assert_ne!(layout.active().unwrap().dir, after_add);

    // Identical package bytes from a different installed origin are not
    // evidence that the same installed app was started.
    let (other_bin, other_payload) = machine.desktop("other");
    for name in svode_install::RUNTIME_BINARIES {
        fs::copy(bin.join(name), other_bin.join(name)).unwrap();
    }
    for path in [".claude-plugin/plugin.json", "skills/svode/SKILL.md"] {
        fs::copy(payload.join(path), other_payload.join(path)).unwrap();
    }
    assert!(matches!(
        prepare_image(&layout, &other_bin, &other_payload).unwrap(),
        Ownership::Taken { .. }
    ));
    assert_eq!(
        layout.active().unwrap().record.binaries.as_deref(),
        Some(other_bin.as_path())
    );
}

#[test]
fn immutable_desktop_rejects_partial_or_linked_package_and_unknown_legacy_previous() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    let companion = bin.join("svode-mcp");
    fs::remove_file(&companion).unwrap();
    assert!(prepare_image(&layout, &bin, &payload).is_err());
    assert!(layout.active().is_none());
    symlink(bin.join("svode"), &companion).unwrap();
    assert!(prepare_image(&layout, &bin, &payload).is_err());
    assert!(layout.active().is_none());
    fs::remove_file(&companion).unwrap();
    fs::copy(bin.join("svode"), &companion).unwrap();
    let link = payload.join("skills/svode/linked.md");
    symlink(payload.join("skills/svode/SKILL.md"), &link).unwrap();
    assert!(prepare_image(&layout, &bin, &payload).is_err());
    assert!(layout.active().is_none());
    fs::remove_file(link).unwrap();
    // The legacy production caller retains its existing linked image;
    // the prepared path must never advertise it as a pinned predecessor.
    take_desktop(&machine, &bin, &payload);
    let legacy = layout.active().unwrap();
    assert!(legacy.server_binary().is_symlink());
    assert_eq!(
        prepare_image(&layout, &bin, &payload).unwrap_err().code,
        "INSTALL_LEGACY_DESKTOP"
    );
    assert_eq!(layout.active().unwrap().dir, legacy.dir);
    assert!(layout.install_status().unwrap().pending.is_none());
    assert_eq!(take_desktop(&machine, &bin, &payload), Ownership::Unchanged);
}

#[test]
fn immutable_desktop_never_retires_for_changed_staged_image_or_publishes_changed_reserved_image() {
    for after_reservation in [false, true] {
        let machine = Machine::new();
        let layout = machine.layout();
        let (bin, payload) = machine.desktop("A");
        prepare_image(&layout, &bin, &payload).unwrap();
        let a = layout.active().unwrap();
        let ServingBundle::Installed(lease) = layout
            .serving_bundle(&a.server_binary().canonicalize().unwrap(), None)
            .unwrap()
        else {
            panic!("leased immutable image")
        };
        let (b_bin, _) = machine.desktop("B");
        replace_package_at_same_path(&bin, &b_bin);
        prepare_image(&layout, &bin, &payload).unwrap();
        let pending = layout.install_status().unwrap().pending.unwrap();
        let candidate = layout.root().join("runtimes").join(&pending.id);
        if after_reservation {
            // The payload is still structurally present but its verified
            // bytes changed after the admission fence was reserved.
            let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
            fs::write(
                candidate
                    .join(svode_install::PAYLOAD)
                    .join("skills/svode/SKILL.md"),
                "changed",
            )
            .unwrap();
            assert!(
                matches!(layout.publish_restart(&id, lease), Err(error) if error.code == "INSTALL_IMAGE_CHANGED")
            );
        } else {
            // Even a link to the exact originally observed executable
            // cannot substitute for the owned immutable copy.
            let server = candidate.join("bin").join(SERVER_BINARY);
            fs::remove_file(&server).unwrap();
            symlink(bin.join(SERVER_BINARY), server).unwrap();
            assert!(
                layout
                    .reserve_restart(|_| panic!("cannot retire for linked image"), || false)
                    .is_err()
            );
            drop(lease);
        }
        assert_eq!(layout.active().unwrap().dir, a.dir);
        assert!(
            layout
                .install_status()
                .unwrap()
                .pending
                .unwrap()
                .error
                .is_some()
        );
        assert_eq!(machine.svode(), "svode A --version\n");
    }
}

#[test]
fn immutable_desktop_rejects_substituted_active_executable_and_cannot_prove_corrupt_rollback() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    prepare_image(&layout, &bin, &payload).unwrap();
    let a = layout.active().unwrap();
    let ServingBundle::Installed(lease) = layout
        .serving_bundle(&a.server_binary().canonicalize().unwrap(), None)
        .unwrap()
    else {
        panic!("leased immutable image")
    };
    let (b_bin, _) = machine.desktop("B");
    replace_package_at_same_path(&bin, &b_bin);
    prepare_image(&layout, &bin, &payload).unwrap();
    let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
    let (transaction, handoff, candidate) = layout.publish_restart(&id, lease).unwrap();
    drop(transaction);

    let b = layout.active().unwrap();
    fs::remove_file(b.binary("svode")).unwrap();
    symlink(bin.join("svode"), b.binary("svode")).unwrap();
    assert!(svode_install::resolve_launch(&layout, "svode").is_err());
    // A fresh serving process cannot admit work from a changed publication.
    drop(handoff);
    assert!(
        layout
            .serving_bundle(&candidate.canonicalize().unwrap(), Some(&id))
            .is_err()
    );
    fs::write(
        a.dir
            .join(svode_install::PAYLOAD)
            .join("skills/svode/SKILL.md"),
        "not A",
    )
    .unwrap();
    assert!(layout.cancel_restart(&id, "candidate failed").is_err());
    assert_eq!(layout.active().unwrap().dir, b.dir);
}

#[test]
fn immutable_desktop_can_stage_over_a_copied_standalone_without_needing_legacy_migration() {
    let machine = Machine::new();
    let layout = machine.layout();
    let archive = machine.archive("A");
    install_standalone(&layout, &archive, "1.0.0").unwrap();
    let a = layout.active().unwrap();
    let files_a = companion_bytes(&a.dir.join("bin"));
    let executable = a.server_binary().canonicalize().unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap() else {
        panic!("leased copied standalone")
    };
    let (bin, payload) = machine.desktop("B");
    assert!(matches!(
        prepare_image(&layout, &bin, &payload).unwrap(),
        Ownership::Pending { .. }
    ));
    let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
    let (transaction, handoff, _) = layout.publish_restart(&id, lease).unwrap();
    drop(transaction);
    assert_eq!(layout.active().unwrap().record.kind, RuntimeKind::Desktop);
    assert_eq!(layout.standalone().unwrap().dir, a.dir);
    drop(handoff);
    assert_eq!(
        layout
            .cancel_restart(&id, "fixture startup failed")
            .unwrap()
            .unwrap()
            .canonicalize()
            .unwrap(),
        executable
    );
    assert_eq!(layout.active().unwrap().dir, a.dir);
    assert_eq!(layout.standalone().unwrap().dir, a.dir);
    assert_image(&layout.active().unwrap(), &files_a, "A");
}

#[test]
fn immutable_desktop_repreparation_recovers_abandoned_damaged_candidate_before_staging() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    prepare_image(&layout, &bin, &payload).unwrap();
    let a = layout.active().unwrap();
    let ServingBundle::Installed(lease) = layout
        .serving_bundle(&a.server_binary().canonicalize().unwrap(), None)
        .unwrap()
    else {
        panic!("leased immutable image")
    };
    let (b_bin, _) = machine.desktop("B");
    replace_package_at_same_path(&bin, &b_bin);
    prepare_image(&layout, &bin, &payload).unwrap();
    let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
    let (transaction, handoff, _) = layout.publish_restart(&id, lease).unwrap();
    drop(transaction);
    drop(handoff);
    let abandoned = layout.active().unwrap();
    fs::remove_file(abandoned.binary("svode")).unwrap();
    // A new preparation recovers the verified predecessor even though the
    // previously published startup candidate has incomplete contents.
    let (c_bin, _) = machine.desktop("C");
    replace_package_at_same_path(&bin, &c_bin);
    assert!(matches!(
        prepare_image(&layout, &bin, &payload).unwrap(),
        Ownership::Taken { previous: Some(previous) } if previous == a.record
    ));
    assert_eq!(machine.svode(), "svode C --version\n");
    assert!(layout.install_status().unwrap().pending.is_none());
}

/// The released Unix v0.0.11 layout had four binaries, no server alias,
/// and a link-only Desktop generation. The installed candidate replaces
/// that same origin; the old copied runtime payload/standby remain on disk.
struct StableRetirementFixture {
    machine: Machine,
    layout: Layout,
    bin: PathBuf,
    payload: PathBuf,
    active: PathBuf,
    standby: Option<PathBuf>,
    binding: LegacyTransitionBinding,
    inventory: LegacyRetiredInventory,
    candidate: svode_install::Runtime,
}

impl StableRetirementFixture {
    fn new(with_standby: bool) -> Self {
        let machine = Machine::new();
        let layout = machine.layout();
        if with_standby {
            install_standalone(&layout, &machine.archive("standby"), "0.0.11").unwrap();
        }
        let (bin, payload) = machine.desktop("legacy");
        take_desktop_ownership(
            &layout,
            &DesktopRuntime {
                binaries: &bin,
                payload: &payload,
                version: "0.0.11",
            },
        )
        .unwrap();
        let active = layout.active().unwrap().dir;
        let standby = layout.standalone().map(|runtime| runtime.dir);
        for runtime in std::iter::once(&active).chain(standby.as_ref()) {
            for name in [
                svode_install::SERVER_BINARY,
                svode_install::LEGACY_SERVER_BINARY,
            ] {
                fs::remove_file(runtime.join("bin").join(name)).unwrap();
            }
            let record = runtime.join("runtime.json");
            let mut value: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
            value.as_object_mut().unwrap().remove("sshBridge");
            fs::write(record, serde_json::to_vec(&value).unwrap()).unwrap();
        }
        let (candidate_bin, _) = machine.desktop("next");
        replace_package_at_same_path(&bin, &candidate_bin);
        let desktop = DesktopRuntime {
            binaries: &bin,
            payload: &payload,
            version: "0.0.12",
        };
        let inventory = layout.inspect_legacy_stable_retirement(&desktop).unwrap();
        let binding = LegacyTransitionBinding {
            // The native installed-source authority is an independent
            // trusted boundary; the fixture supplies a synthetic identity.
            legacy_source_sha256: "a".repeat(64),
            candidate_content_sha256: desktop.immutable_image_sha256().unwrap(),
            host_identity_sha256: "b".repeat(64),
            account_identity_sha256: "c".repeat(64),
        };
        layout
            .begin_legacy_transition(&binding, &inventory)
            .unwrap();
        let candidate = layout
            .prepare_legacy_candidate(&binding, &inventory, &desktop)
            .unwrap();
        Self {
            machine,
            layout,
            bin,
            payload,
            active,
            standby,
            binding,
            inventory,
            candidate,
        }
    }

    fn retire(
        &self,
        inspect: impl FnMut() -> Result<(), svode_install::InstallError>,
    ) -> Result<(), svode_install::InstallError> {
        self.layout
            .retire_legacy_stable_namespace(&self.binding, &self.inventory, inspect)
    }

    fn backup(&self, source: &Path) -> PathBuf {
        self.layout.root().join(".legacy-retired").join(format!(
            "runtime-{}",
            source.file_name().unwrap().to_str().unwrap()
        ))
    }

    fn journal(&self) -> Value {
        serde_json::from_slice(&fs::read(self.layout.root().join("pending-install.json")).unwrap())
            .unwrap()
    }

    fn assert_launchers_pending(&self) {
        let cli = self
            .machine
            .command(&self.layout.launcher("svode"))
            .arg("--version")
            .run();
        assert_eq!(cli.status.code(), Some(69));
        assert!(stdout(&cli).is_empty());
        assert!(
            stderr(&cli).contains("INSTALL_LEGACY_TRANSITION_PENDING"),
            "{}",
            stderr(&cli)
        );
        assert!(!stderr(&cli).contains("Reinstall"));
        let mut mcp = self
            .machine
            .command(&self.layout.launcher("svode-mcp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .start();
        mcp.stdin.take().unwrap().write_all(concat!(
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#, "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_page","arguments":{}}}"#, "\n",
        ).as_bytes()).unwrap();
        let output = mcp.wait_with_output().unwrap();
        assert!(output.status.success());
        let responses = stdout(&output)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(responses.len(), 3);
        assert_eq!(responses[1]["result"]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            responses[1]["result"]["tools"][0]["name"],
            "get_svode_guide"
        );
        let error = &responses[2]["result"]["structuredContent"]["error"];
        assert_eq!(responses[2]["result"]["isError"], true);
        assert_eq!(error["code"], "RUNTIME_UNAVAILABLE");
        assert_eq!(error["reason"], "INSTALL_LEGACY_TRANSITION_PENDING");
        assert!(!error["hint"].as_str().unwrap().contains("Reinstall"));
    }

    fn assert_retired_unpublished(&self) {
        assert!(!self.active.exists());
        assert!(self.backup(&self.active).is_dir());
        if let Some(standby) = &self.standby {
            assert!(!standby.exists());
            assert!(self.backup(standby).is_dir());
        }
        for name in ["current", "standalone"] {
            assert!(fs::symlink_metadata(self.layout.root().join(name)).is_err());
        }
        for name in svode_install::LAUNCHERS {
            assert_eq!(
                fs::read(self.layout.launcher(name)).unwrap(),
                fs::read(self.candidate.binary(svode_install::LAUNCHER_BINARY)).unwrap()
            );
        }
        let stage = self.journal()["legacy_transition"]["launcher_replacement"]["stage"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(fs::symlink_metadata(self.layout.root().join(stage)).is_err());
        assert_eq!(runtime_dirs(&self.layout), 1);
        assert!(
            self.candidate
                .binary(svode_install::SERVER_BINARY)
                .is_file()
        );
        assert!(self.layout.active().is_none());
        assert!(self.layout.standalone().is_none());
        assert!(self.layout.apply_idle_update().is_err());
        assert!(
            self.layout
                .serving_bundle(
                    &fs::canonicalize(self.candidate.server_binary()).unwrap(),
                    None
                )
                .is_err()
        );
        assert_eq!(
            self.journal()["legacy_transition"]["progress"],
            "retired_topology"
        );
    }
}

fn local_boot_platform() -> LegacyBootPlatform {
    if cfg!(target_os = "macos") {
        LegacyBootPlatform::Macos
    } else {
        LegacyBootPlatform::Linux
    }
}

fn boot_observation(fixture: &StableRetirementFixture, generation: &str) -> LegacyBootObservation {
    LegacyBootObservation {
        binding: fixture.binding.clone(),
        retired_inventory: fixture.inventory.clone(),
        generation: LegacyBootGeneration {
            platform: local_boot_platform(),
            generation_sha256: generation.repeat(64),
        },
    }
}

#[test]
fn legacy_boot_boundary_reopens_immutable_b0_and_never_grants_admission() {
    const CHILD_ROOT: &str = "SVODE_TEST_LEGACY_BOOT_ROOT";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = PathBuf::from(root);
        let home = root.parent().unwrap();
        assert_eq!(root.file_name().unwrap(), ".svode");
        assert_eq!(home.file_name().unwrap(), "home");
        assert!(home.parent().unwrap().starts_with(std::env::temp_dir()));
        assert_eq!(
            fs::read(home.join("boot-test-marker")).unwrap(),
            b"isolated boot observation fixture"
        );
        // Synthetic trusted observation independent of the saved journal.
        let report = LegacyBootObservation {
            binding: LegacyTransitionBinding {
                legacy_source_sha256: "a".repeat(64),
                candidate_content_sha256: std::env::var("SVODE_TEST_BOOT_CANDIDATE").unwrap(),
                host_identity_sha256: "b".repeat(64),
                account_identity_sha256: "c".repeat(64),
            },
            retired_inventory: LegacyRetiredInventory {
                topology_sha256: std::env::var("SVODE_TEST_BOOT_TOPOLOGY").unwrap(),
                rollback_sha256: std::env::var("SVODE_TEST_BOOT_ROLLBACK").unwrap(),
            },
            generation: LegacyBootGeneration {
                platform: local_boot_platform(),
                generation_sha256: "d".repeat(64),
            },
        };
        let layout = Layout::at(root);
        let mut observations = 0;
        layout
            .observe_legacy_boot_boundary(|| {
                observations += 1;
                if observations == 3 {
                    // The post-write revalidation is about to start. Exit
                    // after the native durable write and first readback.
                    std::process::exit(73);
                }
                Ok(report.clone())
            })
            .unwrap();
        panic!("failed to reach the committed B0 interruption boundary");
    }
    let fixture = StableRetirementFixture::new(true);
    fixture.retire(|| Ok(())).unwrap();
    assert!(
        fixture.journal()["legacy_transition"]
            .get("boot_baseline")
            .is_none()
    );
    fs::write(
        fixture.machine.home.join("boot-test-marker"),
        b"isolated boot observation fixture",
    )
    .unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "legacy_boot_boundary_reopens_immutable_b0_and_never_grants_admission",
        ])
        .env(CHILD_ROOT, fixture.layout.root())
        .env(
            "SVODE_TEST_BOOT_CANDIDATE",
            &fixture.binding.candidate_content_sha256,
        )
        .env(
            "SVODE_TEST_BOOT_TOPOLOGY",
            &fixture.inventory.topology_sha256,
        )
        .env(
            "SVODE_TEST_BOOT_ROLLBACK",
            &fixture.inventory.rollback_sha256,
        )
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    let b0 = boot_observation(&fixture, "d");
    assert_eq!(
        fixture.journal()["legacy_transition"]["boot_baseline"],
        serde_json::to_value(&b0.generation).unwrap()
    );
    let path = fixture.layout.root().join("pending-install.json");
    let expected = (fs::read(&path).unwrap(), fs::metadata(&path).unwrap().ino());
    let reopened = fixture.machine.layout();
    for (report, result) in [
        (&b0, LegacyBootBoundary::AwaitingRestart),
        (
            &boot_observation(&fixture, "e"),
            LegacyBootBoundary::ChangedGeneration,
        ),
        (&b0, LegacyBootBoundary::AwaitingRestart),
    ] {
        assert_eq!(
            reopened
                .observe_legacy_boot_boundary(|| Ok(report.clone()))
                .unwrap(),
            result
        );
        assert_eq!(
            (fs::read(&path).unwrap(), fs::metadata(&path).unwrap().ino()),
            expected
        );
    }
    fixture.assert_retired_unpublished();
    fixture.assert_launchers_pending();
}

#[test]
fn legacy_boot_boundary_refuses_partial_generic_and_malformed_receipts() {
    let fixture = StableRetirementFixture::new(false);
    for _ in 0..2 {
        let before = fixture.journal();
        assert!(
            fixture
                .layout
                .observe_legacy_boot_boundary(|| {
                    panic!("recorded progress alone must not permit boot observation")
                })
                .is_err()
        );
        assert_eq!(fixture.journal(), before);
        // A generic receipt is intentionally not the physical retirement
        // operation. Even an exact candidate cannot supply that proof.
        fixture
            .layout
            .record_legacy_retired_topology(&fixture.binding, &fixture.inventory)
            .unwrap();
    }

    let retired = StableRetirementFixture::new(false);
    retired.retire(|| Ok(())).unwrap();
    let path = retired.layout.root().join("pending-install.json");
    let original = retired.journal();
    let mut malformed = original.clone();
    malformed["legacy_transition"]["boot_baseline"] =
        serde_json::to_value(&boot_observation(&retired, "0").generation).unwrap();
    fs::write(&path, serde_json::to_vec(&malformed).unwrap()).unwrap();
    assert!(
        retired
            .layout
            .observe_legacy_boot_boundary(|| { panic!("malformed persisted boot evidence") })
            .is_err()
    );
    assert_eq!(retired.journal(), malformed);
    assert!(retired.layout.apply_idle_update().is_err());
    let mut impossible = original;
    impossible["legacy_transition"]["boot_baseline"] =
        serde_json::to_value(&boot_observation(&retired, "d").generation).unwrap();
    impossible["legacy_transition"]["progress"] = serde_json::json!("retiring");
    fs::write(&path, serde_json::to_vec(&impossible).unwrap()).unwrap();
    assert!(
        retired
            .layout
            .observe_legacy_boot_boundary(|| { panic!("pre-retirement boot evidence") })
            .is_err()
    );
    assert_eq!(retired.journal(), impossible);
}

#[test]
fn legacy_boot_boundary_rejects_unknown_foreign_and_changed_fresh_observations() {
    let fixture = StableRetirementFixture::new(true);
    fixture.retire(|| Ok(())).unwrap();
    let b0 = boot_observation(&fixture, "d");
    // Apply all negative observations both before and after recording B0.
    for with_baseline in [false, true] {
        if with_baseline {
            assert_eq!(
                fixture
                    .layout
                    .observe_legacy_boot_boundary(|| Ok(b0.clone()))
                    .unwrap(),
                LegacyBootBoundary::AwaitingRestart
            );
        }
        let before = fixture.journal();
        assert!(
            fixture
                .layout
                .observe_legacy_boot_boundary(|| {
                    Err(svode_install::InstallError::new(
                        "NATIVE_UNKNOWN",
                        "unknown native boot or known live work",
                    ))
                })
                .is_err()
        );
        let valid = boot_observation(&fixture, "e");
        for change in 0..9 {
            let mut wrong = valid.clone();
            match change {
                0 => wrong.binding.legacy_source_sha256 = "f".repeat(64),
                1 => wrong.binding.candidate_content_sha256 = "f".repeat(64),
                2 => wrong.binding.host_identity_sha256 = "f".repeat(64),
                3 => wrong.binding.account_identity_sha256 = "f".repeat(64),
                4 => wrong.retired_inventory.topology_sha256 = "f".repeat(64),
                5 => wrong.retired_inventory.rollback_sha256 = "f".repeat(64),
                6 => wrong.generation.generation_sha256 = "0".repeat(64),
                7 => wrong.generation.generation_sha256 = "not an identity".into(),
                8 => {
                    wrong.generation.platform = match local_boot_platform() {
                        LegacyBootPlatform::Macos => LegacyBootPlatform::Linux,
                        LegacyBootPlatform::Linux => LegacyBootPlatform::Macos,
                    }
                }
                _ => unreachable!(),
            }
            assert!(
                fixture
                    .layout
                    .observe_legacy_boot_boundary(|| Ok(wrong.clone()))
                    .is_err(),
                "wrong observation {change}"
            );
            assert_eq!(fixture.journal(), before);
        }

        let changed = boot_observation(&fixture, "f");
        let mut calls = 0;
        assert!(
            fixture
                .layout
                .observe_legacy_boot_boundary(|| {
                    calls += 1;
                    Ok(if calls == 1 {
                        valid.clone()
                    } else {
                        changed.clone()
                    })
                })
                .is_err()
        );
        assert_eq!(calls, 2);
        assert_eq!(fixture.journal(), before);
    }
    fixture.assert_retired_unpublished();
}

#[test]
fn legacy_boot_boundary_rechecks_actual_retirement_candidate_source_and_journal() {
    let fixture = StableRetirementFixture::new(true);
    fixture.retire(|| Ok(())).unwrap();
    let b0 = boot_observation(&fixture, "d");
    let path = fixture.layout.root().join("pending-install.json");
    let before = fixture.journal();

    // A mutation during the trusted observation must be noticed before a
    // baseline write, rather than leaving evidence for a different source.
    let current = fixture.layout.root().join("current");
    assert!(
        fixture
            .layout
            .observe_legacy_boot_boundary(|| {
                symlink(
                    Path::new("runtimes").join(fixture.active.file_name().unwrap()),
                    &current,
                )
                .unwrap();
                Ok(b0.clone())
            })
            .is_err()
    );
    assert_eq!(fixture.journal(), before);
    fs::remove_file(&current).unwrap();
    let mut other = before.clone();
    other["legacy_transition"]["binding"]["account_identity_sha256"] =
        serde_json::json!("f".repeat(64));
    assert!(
        fixture
            .layout
            .observe_legacy_boot_boundary(|| {
                fs::write(&path, serde_json::to_vec(&other).unwrap()).unwrap();
                Ok(b0.clone())
            })
            .is_err()
    );
    assert_eq!(
        fixture.journal(),
        other,
        "must not overwrite a changed journal"
    );
    fs::write(&path, serde_json::to_vec(&before).unwrap()).unwrap();
    assert_eq!(
        fixture
            .layout
            .observe_legacy_boot_boundary(|| Ok(b0.clone()))
            .unwrap(),
        LegacyBootBoundary::AwaitingRestart
    );
    let committed = fixture.journal();

    for changed_file in [
        fixture.bin.join("svode-mcp"),
        fixture.candidate.binary("svode-mcp"),
        fixture.backup(&fixture.active).join("runtime.json"),
    ] {
        let original = fs::read(&changed_file).unwrap();
        fs::write(&changed_file, b"fixture evidence changed").unwrap();
        assert!(
            fixture
                .layout
                .observe_legacy_boot_boundary(|| {
                    panic!("changed physical evidence must be refused before boot observation")
                })
                .is_err()
        );
        assert_eq!(fixture.journal(), committed);
        fs::write(changed_file, original).unwrap();
    }
    fixture.assert_retired_unpublished();
}

#[test]
fn legacy_boot_boundary_post_write_failure_keeps_pending_and_requires_fresh_observations() {
    let fixture = StableRetirementFixture::new(false);
    fixture.retire(|| Ok(())).unwrap();
    let b0 = boot_observation(&fixture, "d");
    let current = fixture.layout.root().join("current");
    let mut observations = 0;
    assert!(
        fixture
            .layout
            .observe_legacy_boot_boundary(|| {
                observations += 1;
                if observations == 3 {
                    symlink(
                        Path::new("runtimes").join(fixture.active.file_name().unwrap()),
                        &current,
                    )
                    .unwrap();
                    return Ok(boot_observation(&fixture, "e"));
                }
                Ok(b0.clone())
            })
            .is_err()
    );
    assert_eq!(observations, 3);
    let committed = fixture.journal();
    assert_eq!(
        committed["legacy_transition"]["boot_baseline"],
        serde_json::to_value(&b0.generation).unwrap()
    );
    // A failed post-write observation or later reappearance is not a
    // successful boot observation, even though B0 was written durably.
    fixture.assert_launchers_pending();
    assert!(fixture.layout.apply_idle_update().is_err());
    assert!(
        fixture
            .layout
            .observe_legacy_boot_boundary(|| {
                panic!("must refuse reappeared source before comparing boot IDs")
            })
            .is_err()
    );
    assert_eq!(fixture.journal(), committed);
    fs::remove_file(current).unwrap();
    assert_eq!(
        fixture
            .layout
            .observe_legacy_boot_boundary(|| Ok(b0.clone()))
            .unwrap(),
        LegacyBootBoundary::AwaitingRestart
    );
    assert_eq!(fixture.journal(), committed);
    fixture.assert_retired_unpublished();
}

#[test]
fn stable_retirement_moves_only_exact_legacy_namespace_and_keeps_candidate_unselected() {
    for with_standby in [true, false] {
        let fixture = StableRetirementFixture::new(with_standby);
        let unrelated = fixture.machine.home.join("project-data");
        fs::write(&unrelated, b"leave this alone").unwrap();
        let original_bin = fs::metadata(fixture.layout.root().join("bin"))
            .unwrap()
            .ino();
        let original_launchers =
            svode_install::LAUNCHERS.map(|name| fs::read(fixture.layout.launcher(name)).unwrap());
        let original_record = fs::read(fixture.active.join("runtime.json")).unwrap();
        let old_payload = fs::read(
            fixture
                .active
                .join(svode_install::PAYLOAD)
                .join("skills/svode/SKILL.md"),
        )
        .unwrap();
        let original_target = fs::read_link(fixture.active.join("bin/svode")).unwrap();
        let previous_standby = fixture
            .standby
            .as_ref()
            .map(|dir| fs::read(dir.join("bin/svode")).unwrap());
        let candidate_bytes = fs::read(fixture.bin.join("svode")).unwrap();
        fixture.retire(|| Ok(())).unwrap();
        fixture.assert_retired_unpublished();
        assert_eq!(
            fs::metadata(fixture.layout.root().join(".legacy-retired/bin"))
                .unwrap()
                .ino(),
            original_bin
        );
        assert_ne!(
            fs::metadata(fixture.layout.root().join("bin"))
                .unwrap()
                .ino(),
            original_bin
        );
        for (name, original) in svode_install::LAUNCHERS.into_iter().zip(original_launchers) {
            assert_eq!(
                fs::read(fixture.layout.root().join(".legacy-retired/bin").join(name)).unwrap(),
                original
            );
        }
        fixture.assert_launchers_pending();
        assert_eq!(
            fs::read(fixture.backup(&fixture.active).join("runtime.json")).unwrap(),
            original_record
        );
        assert_eq!(
            fs::read(
                fixture
                    .backup(&fixture.active)
                    .join(svode_install::PAYLOAD)
                    .join("skills/svode/SKILL.md")
            )
            .unwrap(),
            old_payload
        );
        assert_eq!(
            fs::read_link(fixture.backup(&fixture.active).join("bin/svode")).unwrap(),
            original_target
        );
        if let Some((standby, original)) = fixture.standby.as_ref().zip(previous_standby) {
            assert_eq!(
                fs::read(fixture.backup(standby).join("bin/svode")).unwrap(),
                original
            );
        }
        assert_eq!(fs::read(&unrelated).unwrap(), b"leave this alone");
        assert_eq!(
            fs::read(fixture.bin.join("svode")).unwrap(),
            candidate_bytes
        );
        assert!(fixture.payload.join(".claude-plugin/plugin.json").is_file());
        let stored = fixture.journal();
        fixture.retire(|| Ok(())).unwrap();
        assert_eq!(fixture.journal(), stored);
    }
}

#[test]
fn stable_retirement_refuses_known_live_and_recovers_partial_exact_retirement() {
    let fixture = StableRetirementFixture::new(true);
    let previous = fixture.journal();
    let busy = || {
        svode_install::InstallError::new(
            "INSTALL_RUNTIME_BUSY",
            "Known native writer is still running",
        )
    };
    assert_eq!(
        fixture.retire(|| Err(busy())).unwrap_err().code,
        "INSTALL_RUNTIME_BUSY"
    );
    assert_eq!(fixture.journal(), previous);
    assert!(!fixture.layout.root().join(".legacy-retired").exists());
    assert!(fixture.active.exists());
    assert!(fixture.standby.as_ref().unwrap().exists());
    let mut checks = 0;
    let error = fixture
        .retire(|| {
            checks += 1;
            if checks >= 4 { Err(busy()) } else { Ok(()) }
        })
        .unwrap_err();
    assert_eq!(error.code, "INSTALL_RUNTIME_BUSY");
    assert_eq!(
        fixture.journal()["legacy_transition"]["progress"],
        "retiring"
    );
    assert!(fixture.journal()["legacy_transition"]["stable_retirement"].is_object());
    assert!(fixture.active.exists());
    let standby = fixture.standby.as_ref().unwrap();
    assert!(!standby.exists());
    assert!(fixture.backup(standby).exists());
    // A caller-supplied progress receipt cannot skip actual reconciliation.
    assert!(
        fixture
            .layout
            .record_legacy_retired_topology(&fixture.binding, &fixture.inventory)
            .is_err()
    );
    let launch = fixture
        .machine
        .command(&fixture.layout.launcher("svode"))
        .arg("--version")
        .run();
    assert!(!launch.status.success());
    assert!(!stdout(&launch).contains("next"));
    let reopened = Layout::at(fixture.layout.root());
    reopened
        .retire_legacy_stable_namespace(&fixture.binding, &fixture.inventory, || Ok(()))
        .unwrap();
    fixture.assert_retired_unpublished();
}

#[test]
fn stable_retirement_rejects_reappearance_tamper_and_unknown_entries() {
    let fixture = StableRetirementFixture::new(true);
    let unknown = fixture.layout.root().join("runtimes/unknown");
    fs::create_dir(&unknown).unwrap();
    let before = fixture.journal();
    assert!(fixture.retire(|| Ok(())).is_err());
    assert_eq!(fixture.journal(), before);
    assert!(unknown.exists());
    assert!(fixture.active.exists());
    fs::remove_dir(&unknown).unwrap();
    fixture.retire(|| Ok(())).unwrap();
    let current = fixture.layout.root().join("current");
    symlink(
        Path::new("runtimes").join(fixture.candidate.dir.file_name().unwrap()),
        &current,
    )
    .unwrap();
    fixture.assert_launchers_pending();
    assert!(fixture.retire(|| Ok(())).is_err());
    fs::remove_file(&current).unwrap();
    symlink(
        Path::new("runtimes").join(fixture.active.file_name().unwrap()),
        &current,
    )
    .unwrap();
    let journal = fixture.journal();
    assert!(fixture.retire(|| Ok(())).is_err());
    assert_eq!(fixture.journal(), journal);
    assert!(current.is_symlink());
    fs::remove_file(current).unwrap();
    let payload = fixture
        .backup(&fixture.active)
        .join(svode_install::PAYLOAD)
        .join("skills/svode/SKILL.md");
    fs::write(payload, b"changed old manifest").unwrap();
    assert!(fixture.retire(|| Ok(())).is_err());
    assert_eq!(fixture.journal(), journal);
}

#[test]
fn stable_retirement_rejects_changed_candidate_source_and_changed_old_origin() {
    let fixture = StableRetirementFixture::new(false);
    let before = fixture.journal();
    let old_link = fixture.active.join("bin/svode");
    let correct = fs::read_link(&old_link).unwrap();
    fs::remove_file(&old_link).unwrap();
    symlink("/not-the-installed-source", &old_link).unwrap();
    assert!(fixture.retire(|| Ok(())).is_err());
    assert_eq!(fixture.journal(), before);
    fs::remove_file(&old_link).unwrap();
    symlink(correct, &old_link).unwrap();
    // Even after an identical link was recreated, the original recorded
    // physical inventory is not the same.
    assert!(fixture.retire(|| Ok(())).is_err());
    assert!(fixture.active.exists());
    assert!(!fixture.layout.root().join(".legacy-retired").exists());
    let second = StableRetirementFixture::new(false);
    fs::write(second.bin.join("svode-mcp"), b"changed installed candidate").unwrap();
    assert!(second.retire(|| Ok(())).is_err());
    assert!(second.active.exists());
}

#[test]
fn stable_retirement_native_abrupt_exit_resumes_exact_journal() {
    const FIXTURE_ROOT: &str = "SVODE_TEST_STABLE_RETIREMENT_ROOT";
    const FIXTURE_STEP: &str = "SVODE_TEST_STABLE_RETIREMENT_STEP";
    if let Some(root) = std::env::var_os(FIXTURE_ROOT) {
        let root = PathBuf::from(root);
        let home = root.parent().unwrap();
        assert_eq!(root.file_name().unwrap(), ".svode");
        assert_eq!(home.file_name().unwrap(), "home");
        assert!(home.parent().unwrap().starts_with(std::env::temp_dir()));
        assert_eq!(
            fs::read(home.join("retirement-test-marker")).unwrap(),
            b"temporary fixture"
        );
        let step = std::env::var(FIXTURE_STEP)
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert!([4, 7, 8].contains(&step));
        let layout = Layout::at(root);
        let journal: Value =
            serde_json::from_slice(&fs::read(layout.root().join("pending-install.json")).unwrap())
                .unwrap();
        let binding =
            serde_json::from_value(journal["legacy_transition"]["binding"].clone()).unwrap();
        let inventory =
            serde_json::from_value(journal["legacy_transition"]["expected_retired"].clone())
                .unwrap();
        let mut observed = 0;
        layout
            .retire_legacy_stable_namespace(&binding, &inventory, || {
                observed += 1;
                if observed == step {
                    // Native boundary: after fsynced standby move (4), before
                    // launcher exchange (7), or after fsynced atomic exchange
                    // but before retaining the original bin directory (8).
                    std::process::exit(73);
                }
                Ok(())
            })
            .unwrap();
        panic!("failed to reach the native interruption boundary");
    }
    for step in [4, 7, 8] {
        let fixture = StableRetirementFixture::new(true);
        let original = fs::metadata(fixture.layout.root().join("bin"))
            .unwrap()
            .ino();
        fs::write(
            fixture.machine.home.join("retirement-test-marker"),
            b"temporary fixture",
        )
        .unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("stable_retirement_native_abrupt_exit_resumes_exact_journal")
            .env(FIXTURE_ROOT, fixture.layout.root())
            .env(FIXTURE_STEP, step.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73));
        let standby = fixture.standby.as_ref().unwrap();
        assert!(!standby.exists());
        assert!(fixture.backup(standby).exists());
        assert_eq!(fixture.active.exists(), step == 4);
        let journal = fixture.journal();
        assert_eq!(journal["legacy_transition"]["progress"], "retiring");
        let stage = fixture.layout.root().join(
            journal["legacy_transition"]["launcher_replacement"]["stage"]
                .as_str()
                .unwrap(),
        );
        assert!(stage.is_dir());
        assert!(fixture.layout.launcher("svode").is_file());
        assert!(fixture.layout.launcher("svode-mcp").is_file());
        if step == 8 {
            assert_eq!(fs::metadata(&stage).unwrap().ino(), original);
            assert_ne!(
                fs::metadata(fixture.layout.root().join("bin"))
                    .unwrap()
                    .ino(),
                original
            );
            fixture.assert_launchers_pending();
        } else {
            assert_ne!(fs::metadata(&stage).unwrap().ino(), original);
            assert_eq!(
                fs::metadata(fixture.layout.root().join("bin"))
                    .unwrap()
                    .ino(),
                original
            );
        }
        assert!(!fixture.layout.root().join(".legacy-retired/bin").exists());
        fixture.retire(|| Ok(())).unwrap();
        fixture.assert_retired_unpublished();
        assert_eq!(
            fs::metadata(fixture.layout.root().join(".legacy-retired/bin"))
                .unwrap()
                .ino(),
            original
        );
    }
}

#[test]
fn stable_retirement_refuses_tampered_staged_or_exchanged_launcher_pair() {
    for interrupted_at in [7, 8] {
        let fixture = StableRetirementFixture::new(true);
        let mut observed = 0;
        assert!(
            fixture
                .retire(|| {
                    observed += 1;
                    if observed == interrupted_at {
                        Err(svode_install::InstallError::new(
                            "INSTALL_RUNTIME_BUSY",
                            "Native source requires recheck",
                        ))
                    } else {
                        Ok(())
                    }
                })
                .is_err()
        );
        let journal = fixture.journal();
        let stage = fixture.layout.root().join(
            journal["legacy_transition"]["launcher_replacement"]["stage"]
                .as_str()
                .unwrap(),
        );
        let original = fs::metadata(fixture.layout.root().join("bin"))
            .unwrap()
            .ino();
        let replaced = if interrupted_at == 7 {
            stage.join("svode")
        } else {
            fixture.layout.launcher("svode")
        };
        fs::write(&replaced, b"not the candidate launcher").unwrap();
        assert!(fixture.retire(|| Ok(())).is_err());
        assert_eq!(fixture.journal(), journal);
        assert_eq!(
            fs::metadata(fixture.layout.root().join("bin"))
                .unwrap()
                .ino(),
            original
        );
        assert!(stage.is_dir());
        assert!(!fixture.layout.root().join(".legacy-retired/bin").exists());
    }
}

#[test]
fn stable_retirement_rejects_prior_absent_bin_receipt_and_never_adopts_unbound_stage() {
    let fixture = StableRetirementFixture::new(false);
    // A crash before the replacement was bound can leave an unused new
    // directory, never a selected or stable path. A retry must not adopt it.
    let orphan = fixture.layout.root().join(".legacy-launchers-abcdef");
    fs::create_dir(&orphan).unwrap();
    for name in svode_install::LAUNCHERS {
        fs::copy(
            fixture.candidate.binary(svode_install::LAUNCHER_BINARY),
            orphan.join(name),
        )
        .unwrap();
    }
    let before = fs::metadata(&orphan).unwrap().ino();
    fixture.retire(|| Ok(())).unwrap();
    fixture.assert_retired_unpublished();
    assert_eq!(fs::metadata(&orphan).unwrap().ino(), before);
    assert_ne!(
        fixture.journal()["legacy_transition"]["launcher_replacement"]["stage"],
        ".legacy-launchers-abcdef"
    );
    // The previous prepared retirement shape was missing stable launchers.
    // Its recorded topology alone is not a current transition receipt.
    let mut previous = fixture.journal();
    previous["legacy_transition"]
        .as_object_mut()
        .unwrap()
        .remove("launcher_replacement");
    fs::remove_dir_all(fixture.layout.root().join("bin")).unwrap();
    let path = fixture.layout.root().join("pending-install.json");
    fs::write(&path, serde_json::to_vec(&previous).unwrap()).unwrap();
    assert!(fixture.retire(|| Ok(())).is_err());
    assert_eq!(fixture.journal(), previous);
    assert!(fs::symlink_metadata(fixture.layout.root().join("bin")).is_err());
    assert!(fixture.layout.apply_idle_update().is_err());
}

/// Run each permission fixture in its own test process with the actual
/// legacy-producing umask (never change the process-wide umask of a
/// concurrently running test suite or the user's shell).
fn permission_fixture_child(test: &str) -> bool {
    const CHILD: &str = "SVODE_TEST_LEGACY_PERMISSION_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        // SAFETY: the fixture subprocess runs this one test, before any
        // fixture files are created.
        unsafe { libc::umask(0o002) };
        return true;
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(test)
        .env(CHILD, test)
        .status()
        .unwrap();
    assert!(status.success());
    false
}

struct LegacyPermissionFixture {
    machine: Machine,
    layout: Layout,
    bin: PathBuf,
    payload: PathBuf,
    active: PathBuf,
    standby: PathBuf,
}

impl LegacyPermissionFixture {
    fn new() -> Self {
        let machine = Machine::new();
        // Explicit safe fixture HOME; the application-managed legacy
        // namespace itself still inherits ordinary umask0002.
        fs::set_permissions(&machine.home, fs::Permissions::from_mode(0o700)).unwrap();
        let layout = machine.layout();
        install_standalone(&layout, &machine.archive("standby"), "0.0.11").unwrap();
        let (bin, payload) = machine.desktop("legacy");
        take_desktop_ownership(
            &layout,
            &DesktopRuntime {
                binaries: &bin,
                payload: &payload,
                version: "0.0.11",
            },
        )
        .unwrap();
        let active = layout.active().unwrap().dir;
        let standby = layout.standalone().unwrap().dir;
        for runtime in [&active, &standby] {
            for binary in [
                svode_install::SERVER_BINARY,
                svode_install::LEGACY_SERVER_BINARY,
            ] {
                fs::remove_file(runtime.join("bin").join(binary)).unwrap();
            }
            let record = runtime.join("runtime.json");
            let mut value: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
            value.as_object_mut().unwrap().remove("sshBridge");
            fs::write(record, serde_json::to_vec(&value).unwrap()).unwrap();
        }
        // The replacement package has its own installed file modes; old
        // stable entries continue to be the actual ordinary-umask result.
        // SAFETY: still this isolated test process only.
        unsafe { libc::umask(0o022) };
        let (new_bin, _) = machine.desktop("next");
        replace_package_at_same_path(&bin, &new_bin);
        unsafe { libc::umask(0o002) };
        let fixture = Self {
            machine,
            layout,
            bin,
            payload,
            active,
            standby,
        };
        assert_eq!(fixture.mode(fixture.layout.root()), 0o775);
        assert_eq!(fixture.mode(&fixture.active.join("runtime.json")), 0o664);
        assert_eq!(fixture.mode(&fixture.machine.home), 0o700);
        fixture
    }

    fn desktop(&self) -> DesktopRuntime<'_> {
        DesktopRuntime {
            binaries: &self.bin,
            payload: &self.payload,
            version: "0.0.12",
        }
    }

    fn mode(&self, path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    fn normalize(
        &self,
        verify: impl FnMut(
            &svode_install::LegacyStablePermissionObservation,
        ) -> Result<(), svode_install::InstallError>,
    ) -> Result<LegacyRetiredInventory, svode_install::InstallError> {
        self.layout
            .normalize_legacy_stable_permissions(&self.desktop(), verify)
    }

    fn assert_still_group_writable(&self) {
        assert_eq!(self.mode(self.layout.root()), 0o775);
        assert_eq!(self.mode(&self.active.join("runtime.json")), 0o664);
        assert_eq!(self.mode(&self.standby), 0o775);
        assert!(self.layout.root().join("current").is_symlink());
        assert!(!self.layout.root().join("pending-install.json").exists());
    }
}

#[test]
fn legacy_permissions_native_umask_normalizes_only_observed_entries_and_feeds_retirement() {
    if !permission_fixture_child(
        "legacy_permissions_native_umask_normalizes_only_observed_entries_and_feeds_retirement",
    ) {
        return;
    }
    let fixture = LegacyPermissionFixture::new();
    let unrelated = fixture.machine.home.join("project-data");
    fs::write(&unrelated, b"leave untouched").unwrap();
    assert_eq!(fixture.mode(&unrelated), 0o664);
    // Neither an ordinary launcher lookup nor the strict retirement
    // inspection implicitly repairs any existing legacy permissions.
    assert!(svode_install::resolve_launch(&fixture.layout, "svode").is_ok());
    assert!(
        fixture
            .layout
            .inspect_legacy_stable_retirement(&fixture.desktop())
            .is_err()
    );
    fixture.assert_still_group_writable();
    let mut observations = Vec::new();
    let inventory = fixture
        .normalize(|observation| {
            assert_eq!(
                observation.namespace,
                fs::canonicalize(fixture.layout.root()).unwrap()
            );
            assert_eq!(observation.candidate_binaries, fixture.bin);
            assert!(
                observation
                    .entries
                    .iter()
                    .any(|entry| entry.path == Path::new("current")
                        && matches!(entry.content, svode_install::ObservedContent::Link { .. }))
            );
            assert!(
                observation
                    .entries
                    .iter()
                    .any(|entry| entry.path.ends_with("runtime.json")
                        && matches!(entry.content, svode_install::ObservedContent::File { .. }))
            );
            observations.push(observation.clone());
            Ok(())
        })
        .unwrap();
    assert_eq!(observations.len(), 3);
    let before = &observations[0];
    let after = &observations[2];
    assert_eq!(before.parent, after.parent);
    assert_eq!(
        before.candidate_content_sha256,
        after.candidate_content_sha256
    );
    assert_eq!(before.entries.len(), after.entries.len());
    for (prior, actual) in before.entries.iter().zip(&after.entries) {
        let mut expected = prior.clone();
        if !matches!(prior.content, svode_install::ObservedContent::Link { .. }) {
            expected.identity.mode &= !0o020;
            expected.identity.changed = actual.identity.changed;
            assert_eq!(actual.identity.mode & 0o022, 0);
        }
        assert_eq!(&expected, actual);
    }
    assert_eq!(fixture.mode(&fixture.machine.home), 0o700);
    assert_eq!(fixture.mode(&unrelated), 0o664);
    assert_eq!(fs::read(&unrelated).unwrap(), b"leave untouched");
    assert_eq!(fixture.mode(&fixture.active.join("runtime.json")), 0o644);
    assert_eq!(
        fixture
            .layout
            .inspect_legacy_stable_retirement(&fixture.desktop())
            .unwrap(),
        inventory
    );
    let mut retries = 0;
    let repeated = fixture
        .normalize(|observed| {
            retries += 1;
            assert_eq!(observed, after);
            Ok(())
        })
        .unwrap();
    assert_eq!(retries, 2);
    assert_eq!(repeated, inventory);
    let binding = LegacyTransitionBinding {
        legacy_source_sha256: "a".repeat(64),
        candidate_content_sha256: fixture.desktop().immutable_image_sha256().unwrap(),
        host_identity_sha256: "b".repeat(64),
        account_identity_sha256: "c".repeat(64),
    };
    fixture
        .layout
        .begin_legacy_transition(&binding, &inventory)
        .unwrap();
    let candidate = fixture
        .layout
        .prepare_legacy_candidate(&binding, &inventory, &fixture.desktop())
        .unwrap();
    fixture
        .layout
        .retire_legacy_stable_namespace(&binding, &inventory, || Ok(()))
        .unwrap();
    assert!(fixture.layout.active().is_none());
    assert!(fixture.layout.standalone().is_none());
    assert!(fixture.layout.launcher("svode").is_file());
    assert!(
        fixture
            .layout
            .serving_bundle(&fs::canonicalize(candidate.server_binary()).unwrap(), None)
            .is_err()
    );
    assert_eq!(fixture.mode(&fixture.machine.home), 0o700);
    assert_eq!(fixture.mode(&unrelated), 0o664);
}

#[test]
fn legacy_permissions_refuses_live_or_changed_observation_and_revalidates_partial_retry() {
    if !permission_fixture_child(
        "legacy_permissions_refuses_live_or_changed_observation_and_revalidates_partial_retry",
    ) {
        return;
    }
    let fixture = LegacyPermissionFixture::new();
    let busy =
        || svode_install::InstallError::new("INSTALL_RUNTIME_BUSY", "Known live native writer");
    assert_eq!(
        fixture.normalize(|_| Err(busy())).unwrap_err().code,
        "INSTALL_RUNTIME_BUSY"
    );
    fixture.assert_still_group_writable();
    let payload = fixture
        .active
        .join(svode_install::PAYLOAD)
        .join("skills/svode/SKILL.md");
    assert!(
        fixture
            .normalize(|_| {
                fs::write(&payload, b"changed while verifier observed").unwrap();
                Ok(())
            })
            .is_err()
    );
    fixture.assert_still_group_writable();

    let retry_fixture = LegacyPermissionFixture::new();
    let mut checks = 0;
    assert_eq!(
        retry_fixture
            .normalize(|observation| {
                checks += 1;
                if checks == 2 {
                    assert_eq!(observation.entries[0].identity.mode & 0o777, 0o755);
                    Err(busy())
                } else {
                    assert_eq!(observation.entries[0].identity.mode & 0o777, 0o775);
                    Ok(())
                }
            })
            .unwrap_err()
            .code,
        "INSTALL_RUNTIME_BUSY"
    );
    assert_eq!(retry_fixture.mode(retry_fixture.layout.root()), 0o755);
    assert_eq!(
        retry_fixture.mode(&retry_fixture.active.join("runtime.json")),
        0o664
    );
    assert!(
        !retry_fixture
            .layout
            .root()
            .join("pending-install.json")
            .exists()
    );
    let mut checked_again = 0;
    let result = retry_fixture
        .normalize(|observation| {
            checked_again += 1;
            assert_eq!(observation.entries[0].identity.mode & 0o777, 0o755);
            Ok(())
        })
        .unwrap();
    assert_eq!(checked_again, 3);
    assert_eq!(
        retry_fixture
            .layout
            .inspect_legacy_stable_retirement(&retry_fixture.desktop())
            .unwrap(),
        result
    );
}

#[test]
fn legacy_permissions_refuses_shared_parent_unknown_entry_and_unrecognized_links() {
    if !permission_fixture_child(
        "legacy_permissions_refuses_shared_parent_unknown_entry_and_unrecognized_links",
    ) {
        return;
    }
    let fixture = LegacyPermissionFixture::new();
    let refuse_before_verifier =
        || fixture.normalize(|_| panic!("unknown namespace must not reach verifier"));
    fs::set_permissions(&fixture.machine.home, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(refuse_before_verifier().is_err());
    assert_eq!(fixture.mode(&fixture.machine.home), 0o775);
    fixture.assert_still_group_writable();
    fs::set_permissions(&fixture.machine.home, fs::Permissions::from_mode(0o700)).unwrap();

    let unknown = fixture.layout.root().join("unknown");
    fs::write(&unknown, b"unknown").unwrap();
    assert!(refuse_before_verifier().is_err());
    fixture.assert_still_group_writable();
    assert_eq!(fixture.mode(&unknown), 0o664);
    fs::remove_file(unknown).unwrap();

    let outside = fixture.machine.home.join("not-application-data");
    fs::write(&outside, b"outside").unwrap();
    let payload = fixture.active.join(svode_install::PAYLOAD);
    let extra = payload.join("unknown-link");
    symlink(&outside, &extra).unwrap();
    assert!(refuse_before_verifier().is_err());
    fixture.assert_still_group_writable();
    assert_eq!(fixture.mode(&outside), 0o664);
    assert_eq!(fs::read(&outside).unwrap(), b"outside");
    fs::remove_file(extra).unwrap();

    let extra = payload.join("unknown-hardlink");
    fs::hard_link(&outside, &extra).unwrap();
    assert!(refuse_before_verifier().is_err());
    fixture.assert_still_group_writable();
    assert_eq!(fixture.mode(&outside), 0o664);
    assert_eq!(fs::metadata(&outside).unwrap().nlink(), 2);
    fs::remove_file(extra).unwrap();

    // Exact known payload *provenance* is the native verifier's duty,
    // not a blanket permission grant to any file under the plugin path.
    let unknown_payload = payload.join("unexpected-data");
    fs::write(&unknown_payload, b"not in the verified package manifest").unwrap();
    assert!(
        fixture
            .normalize(|observation| {
                assert!(
                    observation
                        .entries
                        .iter()
                        .any(|entry| entry.path.ends_with("unexpected-data"))
                );
                Err(svode_install::InstallError::new(
                    "UNVERIFIED_SOURCE",
                    "Unexpected payload file",
                ))
            })
            .is_err()
    );
    fixture.assert_still_group_writable();
    assert_eq!(fixture.mode(&unknown_payload), 0o664);
    fs::remove_file(unknown_payload).unwrap();

    let record = fixture.active.join("runtime.json");
    fs::set_permissions(&record, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(refuse_before_verifier().is_err());
    assert_eq!(fixture.mode(&record), 0o666);
    assert_eq!(fixture.mode(fixture.layout.root()), 0o775);
}

#[test]
fn legacy_permissions_refuses_extended_acl_without_changing_mode() {
    if !permission_fixture_child("legacy_permissions_refuses_extended_acl_without_changing_mode") {
        return;
    }
    let fixture = LegacyPermissionFixture::new();
    let file = fixture.active.join("runtime.json");
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("/bin/chmod")
            .arg("+a")
            .arg("everyone allow read")
            .arg(&file)
            .status()
            .unwrap();
        assert!(status.success(), "native file ACL fixture creation failed");
    }
    #[cfg(target_os = "linux")]
    {
        // Linux native POSIX ACL xattr: owner, named user, owning group,
        // mask and other. This is only the test-owned regular file.
        let mut acl = 2u32.to_le_bytes().to_vec();
        // SAFETY: geteuid has no arguments; choose a distinct named user.
        let named_uid = unsafe { libc::geteuid() }.wrapping_add(1);
        for (tag, perm, id) in [
            (1u16, 6u16, u32::MAX),
            (2, 4, named_uid),
            (4, 6, u32::MAX),
            (0x10, 6, u32::MAX),
            (0x20, 4, u32::MAX),
        ] {
            acl.extend_from_slice(&tag.to_le_bytes());
            acl.extend_from_slice(&perm.to_le_bytes());
            acl.extend_from_slice(&id.to_le_bytes());
        }
        let path = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: C strings, initialized ACL fixture bytes; only our temp file.
        let result = unsafe {
            libc::setxattr(
                path.as_ptr(),
                c"system.posix_acl_access".as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        assert_eq!(
            result,
            0,
            "native ACL fixture: {}",
            std::io::Error::last_os_error()
        );
    }
    let mode = fixture.mode(&file);
    let error = fixture
        .normalize(|_| panic!("ambiguous ACL reached verifier"))
        .unwrap_err();
    assert_eq!(error.code, "INSTALL_LEGACY_PERMISSIONS_UNVERIFIED");
    assert_eq!(fixture.mode(&file), mode);
    assert_eq!(fixture.mode(fixture.layout.root()), 0o775);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires the exact retained official v0.0.11 macOS app mounted read-only"]
fn released_catalog_verifies_actual_copied_official_mac_bytes_without_installing() {
    // Only the actual two launcher copies and copied payload are read from
    // the retained official release. No executable from it is run and no
    // package is installed; the replacement origin is a synthetic fixture.
    let source = PathBuf::from(
        std::env::var_os("SVODE_TEST_OFFICIAL_LEGACY_MAC_APP").expect("mounted official app"),
    );
    assert_eq!(source.file_name().unwrap(), "Svode.app");
    assert!(source.starts_with(std::env::temp_dir()));
    verify_actual_released_catalog(
        &source.join("Contents/MacOS/svode-launcher"),
        &source.join("Contents/Resources/plugins/svode"),
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires the exact retained official v0.0.11 amd64 DEB extracted into a disposable directory"]
fn released_catalog_verifies_actual_copied_official_linux_bytes_without_installing() {
    let source = PathBuf::from(
        std::env::var_os("SVODE_TEST_OFFICIAL_LEGACY_LINUX_DEB_ROOT")
            .expect("extracted official DEB"),
    );
    assert!(source.starts_with(std::env::temp_dir()));
    assert_ne!(source, std::env::temp_dir());
    verify_actual_released_catalog(
        &source.join("usr/bin/svode-launcher"),
        &source.join("usr/lib/Svode/plugins/svode"),
    );
}

#[cfg(any(target_os = "macos", all(target_os = "linux", target_arch = "x86_64")))]
fn verify_actual_released_catalog(old_launcher: &Path, old_payload: &Path) {
    let machine = Machine::new();
    fs::set_permissions(&machine.home, fs::Permissions::from_mode(0o700)).unwrap();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("candidate");
    let relative = Path::new("runtimes/desktop-0.0.11-abc");
    let active = layout.root().join(relative);
    fs::create_dir_all(active.join("bin")).unwrap();
    fs::create_dir_all(layout.root().join("bin")).unwrap();
    symlink(relative, layout.root().join("current")).unwrap();
    for name in ["svode", "svode-mcp", "svode-launcher", "svode-lfs"] {
        symlink(bin.join(name), active.join("bin").join(name)).unwrap();
    }
    for name in svode_install::LAUNCHERS {
        fs::copy(old_launcher, layout.launcher(name)).unwrap();
    }
    let record = svode_install::RuntimeRecord {
        kind: RuntimeKind::Desktop,
        version: "0.0.11".into(),
        binaries: Some(bin.clone()),
        ssh_bridge: false,
        legacy_lineage_sha256: None,
    };
    fs::write(
        active.join("runtime.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    fn copy_regular_tree(source: &Path, target: &Path) {
        assert!(fs::symlink_metadata(source).unwrap().is_dir());
        fs::create_dir_all(target).unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let to = target.join(entry.file_name());
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                copy_regular_tree(&entry.path(), &to);
            } else {
                assert!(kind.is_file());
                fs::copy(entry.path(), to).unwrap();
            }
        }
    }
    let copied_payload = active.join(svode_install::PAYLOAD);
    copy_regular_tree(old_payload, &copied_payload);
    let desktop = DesktopRuntime {
        binaries: &bin,
        payload: &payload,
        version: "0.0.12",
    };

    let exact = layout
        .inspect_released_legacy_stable_retirement(&desktop)
        .unwrap();
    assert_eq!(
        exact,
        layout.inspect_legacy_stable_retirement(&desktop).unwrap()
    );
    assert!(!layout.root().join("pending-install.json").exists());

    // Verify the same production comparison in all pre/post callbacks of
    // the already authorized permission mechanism, using only this fixture.
    // The full native-source and known-live checks are separate later gates.
    let modified = copied_payload.join(".mcp.json");
    let bytes = fs::read(&modified).unwrap();
    fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o775)).unwrap();
    fs::set_permissions(&modified, fs::Permissions::from_mode(0o664)).unwrap();
    fs::write(&modified, b"changed preserved payload").unwrap();
    assert!(
        layout
            .normalize_legacy_stable_permissions(&desktop, |observation| observation
                .verify_released_predecessor())
            .is_err()
    );
    assert_eq!(fs::metadata(layout.root()).unwrap().mode() & 0o7777, 0o775);
    assert_eq!(fs::metadata(&modified).unwrap().mode() & 0o7777, 0o664);
    fs::write(&modified, bytes).unwrap();

    let mut observations = 0;
    let normalized = layout
        .normalize_legacy_stable_permissions(&desktop, |observation| {
            observations += 1;
            observation.verify_released_predecessor()
        })
        .unwrap();
    assert_eq!(observations, 3);
    assert_eq!(fs::metadata(layout.root()).unwrap().mode() & 0o7777, 0o755);
    assert_eq!(fs::metadata(&modified).unwrap().mode() & 0o7777, 0o644);
    assert_eq!(
        fs::read(&modified).unwrap(),
        fs::read(old_payload.join(".mcp.json")).unwrap()
    );
    assert_eq!(
        normalized,
        layout
            .inspect_released_legacy_stable_retirement(&desktop)
            .unwrap()
    );
    assert_eq!(layout.active().unwrap().dir, active);
    assert!(!layout.root().join("pending-install.json").exists());
    assert!(!layout.root().join(".legacy-retired").exists());
}

fn legacy_app_config_fixture(retirement: &StableRetirementFixture) -> (PathBuf, PathBuf) {
    let parent = retirement.machine.home.join("native-config-parent");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    let config = parent.join("app.svode.desktop");
    fs::create_dir(&config).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o775)).unwrap();
    let data = config.join("preserved-data");
    fs::write(&data, b"exact configuration bytes").unwrap();
    (config.canonicalize().unwrap(), data.canonicalize().unwrap())
}

fn app_config_mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

#[test]
fn legacy_app_config_requires_exact_changed_boot_and_preserves_data_parent_and_pending() {
    let fixture = StableRetirementFixture::new(false);
    fixture.retire(|| Ok(())).unwrap();
    let (config, data) = legacy_app_config_fixture(&fixture);
    let parent = config.parent().unwrap();
    let data_inode = fs::metadata(&data).unwrap().ino();
    let parent_before = fs::metadata(parent).unwrap();
    let config_inode = fs::metadata(&config).unwrap().ino();
    let data_mode = app_config_mode(&data);

    // The immutable B0 must already exist. It cannot be inferred from a
    // retired topology receipt or newly recorded by this operation.
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&config, |_| { panic!("no boot baseline") })
            .is_err()
    );
    assert_eq!(app_config_mode(&config), 0o775);
    let b0 = boot_observation(&fixture, "d");
    assert_eq!(
        fixture
            .layout
            .observe_legacy_boot_boundary(|| Ok(b0.clone()))
            .unwrap(),
        LegacyBootBoundary::AwaitingRestart
    );
    let pending_path = fixture.layout.root().join("pending-install.json");
    let pending_before = fs::read(&pending_path).unwrap();
    let pending_inode = fs::metadata(&pending_path).unwrap().ino();
    let b1 = boot_observation(&fixture, "e");

    for mismatch in 0..5 {
        let mut bad = b1.clone();
        match mismatch {
            0 => bad = b0.clone(),
            1 => bad.binding.legacy_source_sha256 = "f".repeat(64),
            2 => bad.binding.host_identity_sha256 = "f".repeat(64),
            3 => bad.binding.account_identity_sha256 = "f".repeat(64),
            4 => bad.retired_inventory.rollback_sha256 = "f".repeat(64),
            _ => unreachable!(),
        }
        assert!(
            fixture
                .layout
                .normalize_legacy_app_config_after_boot(&config, |_| Ok(bad.clone()))
                .is_err()
        );
        assert_eq!(app_config_mode(&config), 0o775);
    }

    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&config, |_| {
                Err(svode_install::InstallError::new(
                    "NATIVE_UNKNOWN",
                    "source continuity or live work unverified",
                ))
            })
            .is_err()
    );
    assert_eq!(app_config_mode(&config), 0o775);

    let mut seen = Vec::new();
    fixture
        .layout
        .normalize_legacy_app_config_after_boot(&config, |observed| {
            assert_eq!(observed.path, config);
            assert_eq!(observed.directory.inode, config_inode);
            assert_eq!(observed.parent.inode, parent_before.ino());
            seen.push(observed.clone());
            Ok(b1.clone())
        })
        .unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].directory.mode & 0o7777, 0o775);
    assert_eq!(seen[1].directory.mode & 0o7777, 0o755);
    assert_eq!(seen[0].parent, seen[1].parent);
    let mut expected = seen[0].clone();
    expected.directory.mode &= !0o020;
    expected.directory.changed = seen[1].directory.changed;
    assert_eq!(seen[1], expected);
    assert_eq!(app_config_mode(&config), 0o755);
    assert_eq!(fs::metadata(&config).unwrap().ino(), config_inode);
    assert_eq!(app_config_mode(parent), parent_before.mode() & 0o7777);
    assert_eq!(fs::metadata(parent).unwrap().ino(), parent_before.ino());
    assert_eq!(fs::read(&data).unwrap(), b"exact configuration bytes");
    assert_eq!(fs::metadata(&data).unwrap().ino(), data_inode);
    assert_eq!(app_config_mode(&data), data_mode);
    assert!(!config.join(".rt").exists());

    let safe = fs::metadata(&config).unwrap();
    fixture
        .layout
        .normalize_legacy_app_config_after_boot(&config, |_| Ok(b1.clone()))
        .unwrap();
    assert_eq!(app_config_mode(&config), 0o755);
    assert_eq!(fs::metadata(&config).unwrap().ino(), config_inode);
    assert_eq!(
        fs::metadata(&config).unwrap().ctime_nsec(),
        safe.ctime_nsec()
    );
    assert_eq!(fs::read(&pending_path).unwrap(), pending_before);
    assert_eq!(fs::metadata(&pending_path).unwrap().ino(), pending_inode);
    fixture.assert_retired_unpublished();
}

#[test]
fn legacy_app_config_postcheck_failure_leaves_pending_and_retry_requires_fresh_proof() {
    let fixture = StableRetirementFixture::new(false);
    fixture.retire(|| Ok(())).unwrap();
    let (config, data) = legacy_app_config_fixture(&fixture);
    let b0 = boot_observation(&fixture, "d");
    fixture
        .layout
        .observe_legacy_boot_boundary(|| Ok(b0.clone()))
        .unwrap();
    let b1 = boot_observation(&fixture, "e");
    let b2 = boot_observation(&fixture, "f");
    let pending = fixture.journal();
    let mut observations = 0;
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&config, |_| {
                observations += 1;
                Ok(if observations == 1 {
                    b1.clone()
                } else {
                    b2.clone()
                })
            })
            .is_err()
    );
    assert_eq!(observations, 2);
    // The exact owned directory may already be durably restricted, but a
    // failed fresh post-check never admits or settles anything.
    assert_eq!(app_config_mode(&config), 0o755);
    assert_eq!(fixture.journal(), pending);
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&config, |_| Ok(b0.clone()))
            .is_err()
    );
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&config, |_| {
                Err(svode_install::InstallError::new(
                    "NATIVE_UNKNOWN",
                    "cannot reverify continuity",
                ))
            })
            .is_err()
    );
    fixture
        .layout
        .normalize_legacy_app_config_after_boot(&config, |_| Ok(b1.clone()))
        .unwrap();
    assert_eq!(fs::read(data).unwrap(), b"exact configuration bytes");
    assert_eq!(fixture.journal(), pending);
    fixture.assert_retired_unpublished();
}

#[test]
fn legacy_app_config_refuses_unsafe_modes_paths_parent_acl_and_replacement_without_chmod() {
    let fixture = StableRetirementFixture::new(false);
    fixture.retire(|| Ok(())).unwrap();
    let (config, data) = legacy_app_config_fixture(&fixture);
    let parent = config.parent().unwrap();
    let b0 = boot_observation(&fixture, "d");
    fixture
        .layout
        .observe_legacy_boot_boundary(|| Ok(b0.clone()))
        .unwrap();
    let b1 = boot_observation(&fixture, "e");
    let pending = fixture.journal();

    for mode in [0o777, 0o770, 0o1775] {
        fs::set_permissions(&config, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            app_config_mode(&config),
            mode,
            "fixture must retain requested mode"
        );
        assert!(
            fixture
                .layout
                .normalize_legacy_app_config_after_boot(&config, |_| {
                    panic!("unknown/shared/special config mode reached verifier")
                })
                .is_err()
        );
        assert_eq!(app_config_mode(&config), mode);
    }
    fs::set_permissions(&config, fs::Permissions::from_mode(0o775)).unwrap();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&config, |_| {
                panic!("unsafe parent reached verifier")
            })
            .is_err()
    );
    assert_eq!(app_config_mode(parent), 0o775);
    assert_eq!(app_config_mode(&config), 0o775);
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();

    let wrong_leaf = parent.join("other.config");
    fs::create_dir(&wrong_leaf).unwrap();
    fs::set_permissions(&wrong_leaf, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&wrong_leaf, |_| {
                panic!("wrong product name reached verifier")
            })
            .is_err()
    );
    assert_eq!(app_config_mode(&wrong_leaf), 0o775);

    let other_parent = fixture.machine.home.join("other-config-parent");
    fs::create_dir(&other_parent).unwrap();
    fs::set_permissions(&other_parent, fs::Permissions::from_mode(0o700)).unwrap();
    let missing = other_parent.join("app.svode.desktop");
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&missing, |_| {
                panic!("missing config reached verifier")
            })
            .is_err()
    );
    assert!(!missing.exists());
    symlink(&config, &missing).unwrap();
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&missing, |_| {
                panic!("linked config reached verifier")
            })
            .is_err()
    );
    assert!(missing.is_symlink());
    assert_eq!(app_config_mode(&config), 0o775);
    fs::remove_file(&missing).unwrap();
    fs::write(&missing, b"not a configuration directory").unwrap();
    fs::set_permissions(&missing, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&missing, |_| {
                panic!("non-directory reached verifier")
            })
            .is_err()
    );
    assert_eq!(app_config_mode(&missing), 0o775);
    assert_eq!(
        fs::read(&missing).unwrap(),
        b"not a configuration directory"
    );
    let parent_alias = fixture.machine.home.join("aliased-config-parent");
    symlink(parent, &parent_alias).unwrap();
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&parent_alias.join("app.svode.desktop"), |_| {
                panic!("linked parent reached verifier")
            })
            .is_err()
    );
    assert_eq!(app_config_mode(&config), 0o775);

    // A same-account replacement during the trusted callback invalidates
    // the exact descriptor identity, before any mode change.
    let original = parent.join("config-original");
    let original_inode = fs::metadata(&config).unwrap().ino();
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&config, |_| {
                fs::rename(&config, &original).unwrap();
                fs::create_dir(&config).unwrap();
                fs::set_permissions(&config, fs::Permissions::from_mode(0o775)).unwrap();
                Ok(b1.clone())
            })
            .is_err()
    );
    assert_eq!(fs::metadata(&original).unwrap().ino(), original_inode);
    assert_eq!(app_config_mode(&original), 0o775);
    assert_eq!(app_config_mode(&config), 0o775);
    assert_eq!(
        fs::read(original.join(data.file_name().unwrap())).unwrap(),
        b"exact configuration bytes"
    );
    assert_eq!(fixture.journal(), pending);
    fixture.assert_retired_unpublished();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn legacy_app_config_refuses_ambiguous_acl_without_chmod() {
    let fixture = StableRetirementFixture::new(false);
    fixture.retire(|| Ok(())).unwrap();
    let (config, _) = legacy_app_config_fixture(&fixture);
    let b0 = boot_observation(&fixture, "d");
    fixture
        .layout
        .observe_legacy_boot_boundary(|| Ok(b0.clone()))
        .unwrap();
    #[cfg(target_os = "macos")]
    assert!(
        Command::new("/bin/chmod")
            .arg("+a")
            .arg("everyone allow list")
            .arg(&config)
            .status()
            .unwrap()
            .success()
    );
    #[cfg(target_os = "linux")]
    {
        // Native POSIX ACL on this test-owned directory only.
        let mut acl = 2u32.to_le_bytes().to_vec();
        // SAFETY: geteuid has no arguments; choose a different named UID.
        let named_uid = unsafe { libc::geteuid() }.wrapping_add(1);
        for (tag, perm, id) in [
            (1u16, 7u16, u32::MAX),
            (2, 4, named_uid),
            (4, 7, u32::MAX),
            (0x10, 7, u32::MAX),
            (0x20, 5, u32::MAX),
        ] {
            acl.extend_from_slice(&tag.to_le_bytes());
            acl.extend_from_slice(&perm.to_le_bytes());
            acl.extend_from_slice(&id.to_le_bytes());
        }
        let path = std::ffi::CString::new(config.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: initialized fixture ACL bytes; only own temporary path.
        assert_eq!(
            unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    c"system.posix_acl_access".as_ptr(),
                    acl.as_ptr().cast(),
                    acl.len(),
                    0,
                )
            },
            0
        );
    }
    let mode = app_config_mode(&config);
    let pending = fixture.journal();
    assert!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&config, |_| {
                panic!("ambiguous ACL reached verifier")
            })
            .is_err()
    );
    assert_eq!(app_config_mode(&config), mode);
    assert_eq!(fixture.journal(), pending);
    fixture.assert_retired_unpublished();
}

#[test]
fn legacy_completion_classifier_preserves_ordinary_pending_and_incomplete_stage_recovery() {
    let machine = Machine::new();
    let layout = machine.layout();
    assert!(layout.guard_ordinary_pending().is_ok());
    install_standalone(&layout, &machine.archive("A"), "1.0.0").unwrap();
    let a = layout.active().unwrap();
    let bytes = fs::read(a.dir.join("runtime.json")).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("legacyLineageSha256"));
    let orphan = layout
        .root()
        .join("runtimes/.staging-ordinary-interruption");
    fs::create_dir(&orphan).unwrap();
    assert!(layout.guard_ordinary_pending().is_ok());
    let executable = a.server_binary().canonicalize().unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap() else {
        panic!("ordinary serving lease");
    };
    assert!(matches!(
        install_standalone(&layout, &machine.archive("B"), "1.0.1").unwrap(),
        StandaloneInstall::Pending { .. }
    ));
    assert!(layout.guard_ordinary_pending().is_ok());
    assert!(!orphan.exists()); // ordinary GC still works
    let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
    let (transaction, handoff, _) = layout.publish_restart(&id, lease).unwrap();
    drop(transaction);
    drop(handoff);
    assert_eq!(
        layout
            .cancel_restart(&id, "ordinary startup loss")
            .unwrap()
            .unwrap()
            .canonicalize()
            .unwrap(),
        executable
    );
    assert_eq!(layout.active().unwrap().dir, a.dir);
    assert_eq!(fs::read(a.dir.join("runtime.json")).unwrap(), bytes);
    assert!(layout.guard_ordinary_pending().is_ok());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn ordinary_removal_machine() -> Machine {
    let machine = Machine::new();
    fs::set_permissions(&machine.home, fs::Permissions::from_mode(0o700)).unwrap();
    install_standalone(&machine.layout(), &machine.archive("A"), "1.2.0").unwrap();
    machine
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn ordinary_removal_cleanup_shares_only_parent_and_retains_idle_lease() {
    const CHILD: &str = "SVODE_TEST_ORDINARY_REMOVAL_UMASK";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new("/bin/sh")
            .args(["-c", "umask 0002; exec \"$@\"", "ordinary-removal-umask"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ordinary_removal_cleanup_shares_only_parent_and_retains_idle_lease",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            stdout(&output),
            stderr(&output)
        );
        return;
    }
    let machine = ordinary_removal_machine();
    let layout = machine.layout();
    let removal = uninstall_standalone(&layout, |_| {
        let independent = fs::File::open(&machine.home).unwrap();
        independent.try_lock_shared().unwrap();
        let writer = fs::File::open(&machine.home).unwrap();
        assert!(matches!(
            writer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        let work = fs::File::open(layout.root()).unwrap();
        assert!(matches!(
            work.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        assert!(layout.active_binary("svode").exists());
        // Config cleanup beside the root may change the parent's directory
        // generation. It must not invalidate the installation cut.
        fs::write(machine.home.join("client-cleanup"), "disconnected").unwrap();
    })
    .unwrap();
    assert_eq!(removal, svode_install::StandaloneRemoval::Active);
    assert!(!layout.root().exists());
    assert_eq!(
        fs::read_to_string(machine.home.join("client-cleanup")).unwrap(),
        "disconnected"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn ordinary_removal_refuses_contended_parent_upgrade_without_removing_runtime() {
    let machine = ordinary_removal_machine();
    let layout = machine.layout();
    let active = layout.active().unwrap().dir;
    let mut competing_reader = None;
    let error = uninstall_standalone(&layout, |_| {
        let reader = fs::File::open(&machine.home).unwrap();
        reader.try_lock_shared().unwrap();
        competing_reader = Some(reader);
    })
    .unwrap_err();
    assert_eq!(error.code, "INSTALL_UPDATE_IN_PROGRESS");
    assert_eq!(layout.active().unwrap().dir, active);
    assert!(layout.launcher("svode").exists());
    drop(competing_reader);
    // Only a new explicit ordinary removal can retry; no recovery or
    // reconnect runs automatically after the rejected conversion.
    uninstall_standalone(&layout, |_| {}).unwrap();
    assert!(!layout.root().exists());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn ordinary_removal_refuses_changed_namespace_record_and_pending_cut() {
    for changed in ["bin", "runtimes", "selector", "record", "pending"] {
        let machine = ordinary_removal_machine();
        let layout = machine.layout();
        let active = layout.active().unwrap().dir;
        if changed == "pending" {
            // Retain an actual ordinary staged pending, not a synthetic
            // legacy or caller-supplied journal.
            let serving = fs::File::open(layout.root()).unwrap();
            serving.lock_shared().unwrap();
            assert!(matches!(
                install_standalone(&layout, &machine.archive("B"), "1.2.1").unwrap(),
                StandaloneInstall::Pending { .. }
            ));
            drop(serving);
        }
        let error = uninstall_standalone(&layout, |_| match changed {
            "bin" => fs::write(layout.root().join("bin/unexpected"), "new").unwrap(),
            "runtimes" => {
                fs::create_dir(layout.root().join("runtimes/.staging-unexpected")).unwrap()
            }
            "selector" => {
                let current = layout.root().join("current");
                let target = fs::read_link(&current).unwrap();
                fs::remove_file(&current).unwrap();
                symlink(target, current).unwrap();
            }
            "record" => {
                let record = active.join("runtime.json");
                let mut value: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
                value["version"] = Value::from("1.2.42");
                fs::write(record, serde_json::to_vec(&value).unwrap()).unwrap();
            }
            "pending" => {
                let journal = layout.root().join("pending-install.json");
                let mut value: Value =
                    serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
                value["error"] = Value::from("changed while disconnecting");
                fs::write(journal, serde_json::to_vec(&value).unwrap()).unwrap();
            }
            _ => unreachable!(),
        })
        .unwrap_err();
        assert_eq!(error.code, "INSTALL_UPDATE_CHANGED", "{changed}: {error}");
        assert!(active.exists(), "{changed}");
        assert!(layout.launcher("svode").exists(), "{changed}");
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn ordinary_removal_never_cleans_busy_or_migration_and_refuses_new_evidence() {
    let machine = ordinary_removal_machine();
    let layout = machine.layout();
    let work = fs::File::open(layout.root()).unwrap();
    work.lock_shared().unwrap();
    assert_eq!(
        uninstall_standalone(&layout, |_| panic!("busy runtime must not clean clients"))
            .unwrap_err()
            .code,
        "INSTALL_RUNTIME_BUSY"
    );
    drop(work);
    let error = uninstall_standalone(&layout, |_| {
        fs::create_dir(layout.root().join(".legacy-retired")).unwrap();
    })
    .unwrap_err();
    assert_eq!(error.code, "INSTALL_LEGACY_COMPLETION_UNVERIFIED");
    assert!(layout.active_binary("svode").exists());
    assert!(layout.root().join(".legacy-retired").exists());
    assert_eq!(
        uninstall_standalone(&layout, |_| panic!(
            "legacy evidence must not clean clients"
        ))
        .unwrap_err()
        .code,
        "INSTALL_LEGACY_COMPLETION_UNVERIFIED"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn ordinary_removal_refuses_linked_desktop_that_reappears_during_cleanup() {
    let machine = ordinary_removal_machine();
    let (binaries, payload) = machine.desktop("D");
    take_desktop(&machine, &binaries, &payload);
    let layout = machine.layout();
    let binary = binaries.join("svode");
    let content = fs::read(&binary).unwrap();
    fs::remove_file(&binary).unwrap();
    assert!(!layout.active().unwrap().runs("svode"));
    assert!(layout.standalone().unwrap().runs("svode"));
    let error = uninstall_standalone(&layout, |_| {
        // A Desktop app can reappear independently of the installation
        // lock and stable namespace: recheck the actual owner predicate.
        svode_testkit::write_executable(&binary, content).unwrap();
    })
    .unwrap_err();
    assert_eq!(error.code, "INSTALL_UPDATE_CHANGED");
    assert!(layout.active().unwrap().runs("svode"));
    assert!(layout.standalone().unwrap().runs("svode"));
    assert!(layout.launcher("svode").exists());

    // With the linked Desktop gone again, the existing ordinary
    // standalone fallback still owns removal.
    fs::remove_file(&binary).unwrap();
    uninstall_standalone(&layout, |_| {
        assert!(!layout.active().unwrap().runs("svode"));
        assert!(layout.standalone().unwrap().runs("svode"));
    })
    .unwrap();
    assert!(!layout.root().exists());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn ordinary_removal_refuses_root_replaced_while_its_original_idle_lease_is_held() {
    let machine = ordinary_removal_machine();
    let layout = machine.layout();
    let retained = machine.home.join("retained-root");
    let error = uninstall_standalone(&layout, |_| {
        fs::rename(layout.root(), &retained).unwrap();
        fs::create_dir(layout.root()).unwrap();
    })
    .unwrap_err();
    assert_eq!(error.code, "INSTALL_LEGACY_PERMISSIONS_UNVERIFIED");
    assert!(fs::read_dir(layout.root()).unwrap().next().is_none());
    assert!(retained.join("bin/svode").is_file());
}

/// Cross-package actual process acceptance. Run explicitly with the freshly
/// built real svode CLI (normal install crate tests use tiny script fixtures).
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
#[ignore = "requires the freshly built actual svode CLI in SVODE_TEST_REAL_CLI"]
fn ordinary_removal_actual_installer_disconnects_with_guarded_real_cli() {
    let cli = PathBuf::from(std::env::var_os("SVODE_TEST_REAL_CLI").unwrap());
    assert!(cli.is_absolute() && cli.is_file());
    let machine = Machine::new();
    fs::set_permissions(&machine.home, fs::Permissions::from_mode(0o700)).unwrap();
    let archive = machine.archive("actual-cli");
    svode_testkit::write_executable(archive.join("bin/svode"), fs::read(cli).unwrap()).unwrap();
    let config = machine.home.join(".codex/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(
        &config,
        "model = \"keep-me\"\n\n[mcp_servers.svode]\ncommand = \"old-svode\"\n\
[mcp_servers.svode.env]\nSVODE_MCP_MANAGED = \"svode-desktop-bridge-v1\"\n",
    )
    .unwrap();
    let run = |binary: &Path, verb: &str| {
        machine
            .command(Path::new("/bin/sh"))
            .args([
                "-c",
                "umask 0002; exec \"$@\"",
                "ordinary-removal-actual-cli",
            ])
            .arg(binary)
            .arg(verb)
            .env(
                "SVODE_PRODUCT_IDENTIFIER",
                "app.svode.desktop.prehost-uninstall-fixture",
            )
            .env("XDG_CONFIG_HOME", machine.home.join(".config"))
            .env("XDG_DATA_HOME", machine.home.join(".local/share"))
            .output()
            .unwrap()
    };
    let output = run(&archive.join("bin/svode-launcher"), "install");
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("Updated the connected agent clients"),
        "{}",
        stdout(&output)
    );
    let shared = machine.home.join(".agents/skills/svode");
    assert!(shared.is_symlink());
    let layout = machine.layout();
    let output = run(&layout.active_binary("svode-launcher"), "uninstall");
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("Disconnected the agent clients"),
        "{}",
        stdout(&output)
    );
    assert!(!shared.is_symlink());
    assert!(!layout.root().exists());
    let preserved = fs::read_to_string(&config).unwrap();
    assert!(preserved.contains("model = \"keep-me\""), "{preserved}");
    assert!(!preserved.contains("mcp_servers.svode"), "{preserved}");
}
