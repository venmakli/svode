//! The stable location through real processes: the installer and the
//! launchers run as the built `svode-launcher` binary in a temporary HOME,
//! desktop ownership through the library as the desktop app calls it.
//! Runtime binaries are scripts that print which runtime they belong to.
#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use serde_json::Value;
use svode_install::host_inspection::{HostInspection, HostInstallation};
use svode_install::{
    DesktopRuntime, Layout, Ownership, RuntimeKind, SERVER_BINARY, ServingBundle,
    StandaloneInstall, install_delivered, install_standalone, prepare_immutable_desktop_ownership,
    uninstall_standalone,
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
    let desktop = DesktopRuntime {
        binaries,
        payload,
        version: "0.0.8",
    };
    prepare_immutable_desktop_ownership(
        &machine.layout(),
        &desktop,
        &desktop.immutable_image_sha256().unwrap(),
    )
    .unwrap()
}

/// Synthesize a pre-7.6b linked Desktop generation on disk so refusal tests
/// verify `INSTALL_LEGACY_DESKTOP` without keeping legacy write code in prod.
fn install_legacy_linked_desktop(machine: &Machine, binaries: &Path, payload: &Path) {
    let layout = machine.layout();
    let dir = layout
        .root()
        .join("runtimes/desktop-0.0.8-00000000000000001");
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for name in svode_install::RUNTIME_BINARIES {
        symlink(binaries.join(name), bin.join(name)).unwrap();
    }
    symlink(SERVER_BINARY, bin.join(svode_install::LEGACY_SERVER_BINARY)).unwrap();
    let dst_payload = dir.join(svode_install::PAYLOAD);
    fs::create_dir_all(dst_payload.join(".claude-plugin")).unwrap();
    fs::create_dir_all(dst_payload.join("skills/svode")).unwrap();
    fs::copy(
        payload.join(".claude-plugin/plugin.json"),
        dst_payload.join(".claude-plugin/plugin.json"),
    )
    .unwrap();
    fs::copy(
        payload.join("skills/svode/SKILL.md"),
        dst_payload.join("skills/svode/SKILL.md"),
    )
    .unwrap();
    fs::write(
        dir.join("runtime.json"),
        serde_json::to_vec(&svode_install::RuntimeRecord {
            kind: RuntimeKind::Desktop,
            version: "0.0.8".into(),
            binaries: Some(binaries.to_path_buf()),
            ssh_bridge: true,
        })
        .unwrap(),
    )
    .unwrap();
    let current = layout.root().join("current");
    let _ = fs::remove_file(&current);
    symlink("runtimes/desktop-0.0.8-00000000000000001", &current).unwrap();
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

// Like the actual server, observe the nonblocking installation lock again
// if the previous holder has not released it yet. On Linux a concurrent
// fork can retain an otherwise dropped descriptor until exec.
fn reserve_idle_restart(layout: &Layout) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if let Some(id) = layout.reserve_restart(|_| true, || false).unwrap() {
            return id;
        }
        let pending = layout.install_status().unwrap().pending.unwrap();
        assert!(
            pending.error.is_none() && !pending.restarting,
            "{pending:?}"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "reservation remained contended"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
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
fn portable_ignores_unrelated_root_names_without_reading_artifacts_or_executing_bundle() {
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
        ("notes", "file"),
        ("old", "directory"),
        ("dangling", "symlink"),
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
        assert_eq!(report, ordinary);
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
        if form == "directory" {
            fs::remove_dir(&path).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
        assert_eq!(machine.inspect_portable(), ordinary);
        assert_eq!(consent_digest(&machine.inspect_portable()).unwrap(), digest);
    }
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
    let mut invalid = serde_json::to_value(&record).unwrap();
    invalid["kind"] = false.into();
    let invalid_bytes = serde_json::to_vec(&invalid).unwrap();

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
        fs::write(&manifest, &invalid_bytes).unwrap();
        assert_portable_refusal(&machine.inspect_portable(), "INVALID_RUNTIME");
        assert!(layout.guard_ordinary_pending().is_err());
        assert_eq!(fs::read(&manifest).unwrap(), invalid_bytes);
        fs::remove_dir_all(path).unwrap();
    }

    // Selected records undergo the same validation as unselected ones.
    let active_manifest = layout.active().unwrap().dir.join("runtime.json");
    let active_bytes = fs::read(&active_manifest).unwrap();
    fs::write(&active_manifest, &invalid_bytes).unwrap();
    assert_portable_refusal(&machine.inspect_portable(), "INVALID_RUNTIME");
    assert!(layout.guard_ordinary_pending().is_err());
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
    let artifact = layout.root().join("pending-install.json");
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
    let reserved_start = second(&reserved, b"\0present\0");
    let mut mismatched = ordinary[..ordinary_end].to_vec();
    mismatched.extend(&reserved[reserved_start..]);
    assert_portable_refusal(&parse(&mismatched).unwrap(), "INSTALL_UPDATE_IN_PROGRESS");
    let mut reversed = reserved[..reserved_start].to_vec();
    reversed.extend(&ordinary[ordinary_end..]);
    assert_portable_refusal(&parse(&reversed).unwrap(), "INSTALL_UPDATE_IN_PROGRESS");
    fs::remove_file(artifact).unwrap();

    // An over-limit runtime inventory cannot establish a valid installation.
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
fn invalid_journal_is_neither_an_ordinary_update_nor_activation_evidence() {
    let machine = Machine::new();
    let layout = machine.layout();
    install_standalone(&layout, &machine.archive("A"), "1.0.0").unwrap();
    let active = layout.active().unwrap();
    let journal = layout.root().join("pending-install.json");
    let ordinary = serde_json::json!({
        "candidate": "standalone-1.0.1-next",
        "previous": null, "standalone": null, "phase": "waiting",
        "confirmation": null, "error": null
    });
    for key in ["candidate", "phase"] {
        for value in [Value::Null, serde_json::json!({}), serde_json::json!(false)] {
            let mut reserved = ordinary.clone();
            reserved[key] = value;
            let bytes = serde_json::to_vec(&reserved).unwrap();
            fs::write(&journal, &bytes).unwrap();
            assert!(layout.guard_ordinary_pending().is_err());
            assert!(layout.apply_idle_update().is_err());
            assert!(install_standalone(&layout, &machine.archive("B"), "1.0.1").is_err());
            assert!(svode_install::resolve_launch(&layout, "svode").is_err());
            assert!(!svode_install::host_inspection::can_deliver(
                &machine.inspect_portable()
            ));
            assert_eq!(layout.active().unwrap().dir, active.dir);
            assert_eq!(fs::read(&journal).unwrap(), bytes);
        }
    }
    for bytes in [b"{".as_slice(), br#"{"candidate":"#] {
        fs::write(&journal, bytes).unwrap();
        assert!(layout.guard_ordinary_pending().is_err());
        assert!(!svode_install::host_inspection::can_deliver(
            &machine.inspect_portable()
        ));
        assert_eq!(fs::read(&journal).unwrap(), bytes);
    }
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

    let id = reserve_idle_restart(&layout);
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
    // Busy installer: the server must defer an idle reservation without
    // crossing its admission fence or modifying the pending update.
    let held = fs::File::open(&machine.home).unwrap();
    held.lock().unwrap();
    assert!(
        layout
            .reserve_restart(|_| panic!("busy installer"), || false)
            .unwrap()
            .is_none()
    );
    held.unlock().unwrap();
    assert_eq!(
        layout.install_status().unwrap().pending.as_ref(),
        Some(&pending)
    );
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
        fs::read(layout.active_binary(svode_install::SERVER_BINARY)).unwrap(),
        fs::read(binaries.join(svode_install::SERVER_BINARY)).unwrap(),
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

    let desktop = DesktopRuntime {
        binaries: &binaries,
        payload: &payload,
        version: "0.0.8",
    };
    let error = prepare_immutable_desktop_ownership(
        &layout,
        &desktop,
        &desktop.immutable_image_sha256().unwrap(),
    )
    .unwrap_err();
    assert_eq!(error.code, "INSTALL_IMAGE_CHANGED");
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
    let desktop = DesktopRuntime {
        binaries: &binaries,
        payload: &payload,
        version: "0.0.8",
    };
    let error = prepare_immutable_desktop_ownership(
        &machine.layout(),
        &desktop,
        &desktop.immutable_image_sha256().unwrap(),
    )
    .unwrap_err();
    assert_eq!(error.code, "STABLE_LOCATION_IS_PROJECT");
    assert!(!machine.home.join(".svode/bin").exists());
    let layout = machine.layout();
    let binary = layout.launcher("svode");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::write(&binary, "project file").unwrap();
    let error =
        uninstall_standalone(&layout, |_| panic!("never disconnect a project")).unwrap_err();
    assert_eq!(error.code, "STABLE_LOCATION_IS_PROJECT");
    assert_eq!(fs::read_to_string(binary).unwrap(), "project file");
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
    let desktop = DesktopRuntime {
        binaries: &binaries,
        payload: &payload,
        version: svode_install::VERSION,
    };
    prepare_immutable_desktop_ownership(
        &machine.layout(),
        &desktop,
        &desktop.immutable_image_sha256().unwrap(),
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

/// Model both the previous name and its actual pre-image runtime record.
fn legacy_only(dir: &Path) {
    use svode_install::LEGACY_SERVER_BINARY;
    let manifest = dir.join("runtime.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("imageSha256");
    fs::write(manifest, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    let bin = dir.join("bin");
    fs::remove_file(bin.join(LEGACY_SERVER_BINARY)).unwrap();
    fs::rename(bin.join(SERVER_BINARY), bin.join(LEGACY_SERVER_BINARY)).unwrap();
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
    legacy_only(&old.dir);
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

    let id = reserve_idle_restart(&layout);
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
fn same_version_desktop_takeover_refuses_legacy_linked_generation() {
    use svode_install::LEGACY_SERVER_BINARY;
    let machine = Machine::new();
    let layout = machine.layout();
    let (binaries, payload) = machine.desktop("desktop");
    install_legacy_linked_desktop(&machine, &binaries, &payload);
    let old = layout.active().unwrap();
    legacy_only(&old.dir);
    let legacy_source = binaries.join(LEGACY_SERVER_BINARY);
    fs::rename(binaries.join(SERVER_BINARY), &legacy_source).unwrap();
    fs::remove_file(old.binary(LEGACY_SERVER_BINARY)).unwrap();
    symlink(&legacy_source, old.binary(LEGACY_SERVER_BINARY)).unwrap();
    let before = machine.inspect_portable();
    assert_eq!(machine.inspect_host(), before);
    assert!(
        matches!(before.installation, HostInstallation::Installed { active, .. } if active.kind == RuntimeKind::Desktop)
    );
    fs::remove_file(legacy_source).unwrap();
    assert!(!old.runs_server());
    svode_testkit::write_executable(binaries.join(SERVER_BINARY), "#!/bin/sh\necho new-server\n")
        .unwrap();
    let desktop = DesktopRuntime {
        binaries: &binaries,
        payload: &payload,
        version: "0.0.8",
    };
    assert_eq!(
        prepare_immutable_desktop_ownership(
            &layout,
            &desktop,
            &desktop.immutable_image_sha256().unwrap(),
        )
        .unwrap_err()
        .code,
        "INSTALL_LEGACY_DESKTOP"
    );
    assert_eq!(layout.active().unwrap().dir, old.dir);
}

#[test]
fn a_legacy_pending_candidate_can_be_published_by_the_new_installer() {
    use svode_install::LEGACY_SERVER_BINARY;
    let machine = Machine::new();
    let layout = machine.layout();
    install_standalone(&layout, &machine.archive("A"), "1.0.0").unwrap();
    legacy_only(&layout.active().unwrap().dir);
    let ServingBundle::Installed(lease) = layout
        .serving_bundle(&layout.active_server_binary().canonicalize().unwrap(), None)
        .unwrap()
    else {
        panic!("legacy lease required");
    };
    install_standalone(&layout, &machine.archive("B"), "1.1.0").unwrap();
    let pending = layout.install_status().unwrap().pending.unwrap();
    let candidate = layout.root().join("runtimes").join(&pending.id).join("bin");
    legacy_only(candidate.parent().unwrap());
    assert_eq!(machine.inspect_host(), machine.inspect_portable());
    let id = reserve_idle_restart(&layout);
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
    legacy_only(&active.dir);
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
    let desktop = DesktopRuntime {
        binaries,
        payload,
        version: "1.0.0",
    };
    svode_install::prepare_immutable_desktop_ownership(
        layout,
        &desktop,
        &desktop.immutable_image_sha256()?,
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

#[test]
fn immutable_desktop_observed_image_must_match_before_any_installation_write() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    let desktop = DesktopRuntime {
        binaries: &bin,
        payload: &payload,
        version: "1.0.0",
    };
    let verified = desktop.immutable_image_sha256().unwrap();
    fs::write(payload.join("skills/svode/SKILL.md"), "new source bytes").unwrap();
    assert_eq!(
        svode_install::prepare_immutable_desktop_ownership(&layout, &desktop, &verified)
            .unwrap_err()
            .code,
        "INSTALL_IMAGE_CHANGED"
    );
    assert!(!layout.root().exists());
}

#[test]
fn unchanged_desktop_launch_selects_the_exact_checked_server() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (binaries, payload) = machine.desktop("A");
    let desktop = DesktopRuntime {
        binaries: &binaries,
        payload: &payload,
        version: "1.0.0",
    };
    let image = desktop.immutable_image_sha256().unwrap();
    prepare_image(&layout, &binaries, &payload).unwrap();

    let (selected, ownership) =
        svode_install::prepare_immutable_desktop_server(&layout, &desktop, &image, false).unwrap();
    assert_eq!(ownership, Ownership::Unchanged);
    assert_eq!(
        selected,
        svode_install::select_installed_server(&layout).unwrap()
    );

    fs::write(&selected, "changed installed bytes").unwrap();
    assert_eq!(
        svode_install::prepare_immutable_desktop_server(&layout, &desktop, &image, false)
            .unwrap_err()
            .code,
        "INSTALL_IMAGE_CHANGED"
    );
}

#[test]
fn waiting_desktop_cannot_publish_another_generation_or_retry_a_failed_image() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    prepare_image(&layout, &bin, &payload).unwrap();
    let before = svode_install::select_installed_server(&layout).unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&before, None).unwrap() else {
        panic!("no serving lease")
    };
    let stage = |marker| {
        let (next, _) = machine.desktop(marker);
        replace_package_at_same_path(&bin, &next);
        let Ownership::Pending { update, .. } = prepare_image(&layout, &bin, &payload).unwrap()
        else {
            panic!("expected waiting image")
        };
        update
    };
    let first = stage("B");
    assert!(layout.desktop_update_waiting(&first).unwrap());
    let second = stage("C");
    let status = layout.install_status().unwrap();
    drop(lease);
    assert_eq!(
        layout.apply_waiting_desktop(&first).unwrap_err().code,
        "INSTALL_UPDATE_IN_PROGRESS"
    );
    assert_eq!(
        layout.desktop_update_waiting(&first).unwrap_err().code,
        "INSTALL_UPDATE_CHANGED"
    );
    assert_eq!(layout.install_status().unwrap(), status);
    let id = status.pending.unwrap().id;
    let candidate = layout.root().join("runtimes").join(&id);
    fs::write(
        candidate
            .join(svode_install::PAYLOAD)
            .join(".claude-plugin/plugin.json"),
        "corrupt",
    )
    .unwrap();
    assert_eq!(
        layout.apply_waiting_desktop(&second).unwrap_err().code,
        "INSTALL_IMAGE_CHANGED"
    );
    let failure = layout.desktop_update_waiting(&second).unwrap_err();
    assert_eq!(failure.code, "INSTALL_UPDATE_FAILED");
    assert!(failure.message.contains("INSTALL_IMAGE_CHANGED"));
    assert_eq!(layout.install_status().unwrap().pending.unwrap().id, id);
    assert_eq!(
        svode_install::select_installed_server(&layout).unwrap(),
        before
    );
}

#[test]
fn waiting_desktop_preserves_publication_failure() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    prepare_image(&layout, &bin, &payload).unwrap();
    let before = svode_install::select_installed_server(&layout).unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&before, None).unwrap() else {
        panic!("no serving lease")
    };
    let (next, _) = machine.desktop("B");
    replace_package_at_same_path(&bin, &next);
    svode_testkit::write_executable(bin.join(SERVER_BINARY), "#!/bin/sh\nexit 1\n").unwrap();
    let Ownership::Pending { update, .. } = prepare_image(&layout, &bin, &payload).unwrap() else {
        panic!("expected waiting image")
    };
    drop(lease);
    let error = layout.apply_waiting_desktop(&update).unwrap_err();
    assert_eq!(error.code, "INSTALL_RUNTIME_START_FAILED");
    let status = layout.install_status().unwrap();
    assert_eq!(status.pending.unwrap().error, Some(error.to_string()));
    assert_eq!(
        svode_install::select_installed_server(&layout).unwrap(),
        before
    );
}

#[test]
fn immutable_desktop_selection_pins_current_generation_and_reuses_identical_pending() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    prepare_image(&layout, &bin, &payload).unwrap();
    let before = svode_install::select_installed_server(&layout).unwrap();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let indicator = svode_install::InstalledPeerImage::for_observation(&layout).unwrap();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert_eq!(indicator.indicator_executable(), Some(before.as_path()));
    let selected = layout.active().unwrap();
    assert_eq!(before, selected.server_binary().canonicalize().unwrap());
    assert!(!before.starts_with(layout.root().join("current")));
    let ServingBundle::Installed(lease) = layout.serving_bundle(&before, None).unwrap() else {
        panic!("selected installed generation must hold its own lease")
    };
    let (new_bin, _) = machine.desktop("B");
    replace_package_at_same_path(&bin, &new_bin);
    let outcome = prepare_image(&layout, &bin, &payload).unwrap();
    assert!(matches!(&outcome, Ownership::Pending { active, .. } if active == &selected.record));
    assert_eq!(outcome.replaced_version("2"), None);
    let pending = layout.install_status().unwrap().pending.unwrap();
    layout
        .confirm_update(&pending.id, "confirmed-work".to_owned())
        .unwrap();
    let journal = fs::read(layout.root().join("pending-install.json")).unwrap();
    assert_eq!(prepare_image(&layout, &bin, &payload).unwrap(), outcome);
    assert_eq!(
        fs::read(layout.root().join("pending-install.json")).unwrap(),
        journal
    );
    assert_eq!(runtime_dirs(&layout), 2);
    assert_eq!(
        svode_install::select_installed_server(&layout).unwrap(),
        before
    );
    drop(lease);
    assert!(layout.apply_idle_update().unwrap());
    let after = svode_install::select_installed_server(&layout).unwrap();
    assert_ne!(before, after);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        assert!(indicator.recheck(&layout).is_err());
        let next = svode_install::InstalledPeerImage::for_observation(&layout).unwrap();
        assert_eq!(next.indicator_executable(), Some(after.as_path()));
    }
    assert!(after.is_file());
    // The previous physical path is never rebound to the new image.
    assert!(!before.exists());
}

#[test]
fn immutable_desktop_selection_shares_reads_and_refuses_a_held_writer() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    prepare_image(&layout, &bin, &payload).unwrap();
    let expected = svode_install::select_installed_server(&layout).unwrap();

    let select_while_locked = |lock: File| {
        let layout = layout.clone();
        let (send, receive) = std::sync::mpsc::channel();
        let observer = std::thread::spawn(move || {
            send.send(svode_install::select_installed_server(&layout))
                .unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(5));
        drop(lock);
        observer.join().unwrap();
        result.expect("installed selection should finish while the lock is held")
    };
    let reader = File::open(layout.root().parent().unwrap()).unwrap();
    reader.lock_shared().unwrap();
    assert_eq!(select_while_locked(reader).unwrap(), expected);

    let writer = File::open(layout.root().parent().unwrap()).unwrap();
    writer.lock().unwrap();
    assert_eq!(
        select_while_locked(writer).unwrap_err().code,
        "INSTALL_UPDATE_IN_PROGRESS"
    );
    assert_eq!(
        svode_install::select_installed_server(&layout).unwrap(),
        expected
    );
}

#[test]
fn immutable_desktop_selection_refuses_unknown_or_linked_current_instead_of_fallback() {
    let machine = Machine::new();
    let layout = machine.layout();
    assert!(svode_install::select_installed_server(&layout).is_err());
    assert!(!layout.root().exists());
    let (bin, payload) = machine.desktop("legacy");
    install_legacy_linked_desktop(&machine, &bin, &payload);
    assert_eq!(
        svode_install::select_installed_server(&layout)
            .unwrap_err()
            .code,
        "INSTALL_LEGACY_DESKTOP"
    );
    assert!(layout.active().unwrap().server_binary().is_file());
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
    assert!(matches!(
        prepare_image(&layout, &bin, &payload).unwrap(),
        Ownership::Pending { active, .. } if active == a.record
    ));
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
    let joining = svode_install::observe_installed_peer(&layout).unwrap();
    let expect_handoff = || {
        assert!(matches!(
            svode_install::observe_installed_peer(&layout),
            Err(error) if error.code == "INSTALL_UPDATE_IN_PROGRESS"
        ))
    };
    let id = reserve_idle_restart(&layout);
    assert_eq!(
        joining.recheck(&layout).unwrap_err().code,
        "INSTALL_UPDATE_IN_PROGRESS"
    );
    expect_handoff();
    assert_eq!(id, pending.id);
    let (transaction, handoff, candidate) = layout.publish_restart(&id, lease).unwrap();
    assert!(
        matches!(layout.try_install_status(), Err(error) if error.code == "INSTALL_UPDATE_IN_PROGRESS")
    );
    drop(transaction);
    expect_handoff();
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
    let selected = svode_install::observe_installed_peer(&layout).unwrap();
    assert_eq!(
        selected.executable().canonicalize().unwrap(),
        candidate.canonicalize().unwrap()
    );
    selected.recheck(&layout).unwrap();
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
        let Ownership::Pending { update, .. } = prepare_image(&layout, &bin, &payload).unwrap()
        else {
            panic!("expected waiting image")
        };
        let id = reserve_idle_restart(&layout);
        assert_eq!(
            layout.desktop_update_waiting(&update).unwrap_err().code,
            "INSTALL_UPDATE_IN_PROGRESS"
        );
        let (transaction, handoff, _) = layout.publish_restart(&id, lease).unwrap();
        drop(transaction);
        // The replacement's prehost read and a concurrent client polling
        // status must both succeed while its inherited lease is live.
        let ingress = File::open(layout.root().parent().unwrap()).unwrap();
        ingress.lock_shared().unwrap();
        assert!(
            layout
                .try_install_status()
                .unwrap()
                .pending
                .unwrap()
                .restarting
        );
        assert_eq!(
            layout.desktop_update_waiting(&update).unwrap_err().code,
            "INSTALL_UPDATE_IN_PROGRESS"
        );
        assert_eq!(fs::read(layout.launcher("svode")).unwrap(), launcher_b);
        drop(handoff);
        if interrupted {
            assert!(
                matches!(layout.try_install_status(), Err(e) if e.code == "INSTALL_UPDATE_IN_PROGRESS")
            );
            assert_eq!(fs::read(layout.launcher("svode")).unwrap(), launcher_b);
        }
        drop(ingress);
        if interrupted {
            assert!(
                layout
                    .try_install_status()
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
        assert_eq!(
            layout.desktop_update_waiting(&update).unwrap_err().code,
            "INSTALL_UPDATE_FAILED"
        );
        assert_eq!(layout.active().unwrap().dir, a.dir);
        assert_image(&layout.active().unwrap(), &files_a, "A");
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let restored = svode_install::InstalledPeerImage::for_observation(&layout).unwrap();
            assert_eq!(restored.indicator_executable(), Some(executable.as_path()));
        }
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
    // A pre-cutover linked Desktop generation on disk must never be
    // advertised as a pinned predecessor.
    install_legacy_linked_desktop(&machine, &bin, &payload);
    let legacy = layout.active().unwrap();
    assert!(legacy.server_binary().is_symlink());
    assert_eq!(
        prepare_image(&layout, &bin, &payload).unwrap_err().code,
        "INSTALL_LEGACY_DESKTOP"
    );
    assert_eq!(layout.active().unwrap().dir, legacy.dir);
    assert!(layout.install_status().unwrap().pending.is_none());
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
            let id = reserve_idle_restart(&layout);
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
    let id = reserve_idle_restart(&layout);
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
    let id = reserve_idle_restart(&layout);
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
fn immutable_desktop_removal_preserves_accepted_work_then_promotes_exact_standby() {
    let machine = Machine::new();
    let layout = machine.layout();
    install_standalone(&layout, &machine.archive("A"), "1.0.0").unwrap();
    let standby = layout.active().unwrap();
    let (bin, payload) = machine.desktop("D");
    prepare_image(&layout, &bin, &payload).unwrap();
    let desktop = layout.active().unwrap();
    fs::remove_file(bin.join("svode")).unwrap();
    assert_eq!(machine.svode(), "svode D --version\n");
    assert_eq!(layout.active().unwrap().dir, desktop.dir);
    let binary = desktop.server_binary().canonicalize().unwrap();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let indicator = svode_install::InstalledPeerImage::for_observation(&layout).unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&binary, None).unwrap() else {
        panic!("live Desktop");
    };
    fs::remove_dir_all(machine.home.join("Applications")).unwrap();
    assert_eq!(machine.svode(), "svode D --version\n");
    assert_eq!(layout.active().unwrap().dir, desktop.dir);
    drop(lease);
    assert_eq!(machine.svode(), "svode A --version\n");
    assert_eq!(layout.active().unwrap().dir, standby.dir);
    assert_eq!(layout.standalone().unwrap().dir, standby.dir);
    assert_eq!(payload_marker(&layout), "A");
    assert!(!desktop.dir.exists());
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        assert!(indicator.recheck(&layout).is_err());
        let fallback = svode_install::InstalledPeerImage::for_observation(&layout).unwrap();
        assert!(fallback.indicator_executable().is_none());
    }
    let (bin, payload) = machine.desktop("E");
    prepare_image(&layout, &bin, &payload).unwrap();
    assert_eq!(machine.svode(), "svode E --version\n");
    assert_eq!(layout.standalone().unwrap().dir, standby.dir);
}

#[test]
fn immutable_desktop_removal_without_usable_standby_refuses_launch() {
    for mode in [
        "absent",
        "incomplete",
        "broken",
        "linked",
        "foreign",
        "legacy",
    ] {
        let machine = Machine::new();
        let layout = machine.layout();
        if mode != "absent" {
            install_standalone(&layout, &machine.archive("A"), "1.0.0").unwrap();
        }
        let (bin, payload) = machine.desktop("D");
        prepare_image(&layout, &bin, &payload).unwrap();
        let desktop = layout.active().unwrap();
        fs::remove_dir_all(machine.home.join("Applications")).unwrap();
        if let Some(standby) = layout.standalone() {
            match mode {
                "incomplete" => fs::remove_file(standby.binary("svode-lfs")).unwrap(),
                "broken" => {
                    svode_testkit::write_executable(standby.server_binary(), "#!/bin/sh\nexit 1\n")
                        .unwrap();
                }
                "linked" => {
                    let path = standby.binary("svode");
                    fs::remove_file(&path).unwrap();
                    symlink("/bin/echo", &path).unwrap();
                }
                "foreign" => {
                    fs::remove_file(layout.root().join("standalone")).unwrap();
                    symlink(
                        fs::read_link(layout.root().join("current")).unwrap(),
                        layout.root().join("standalone"),
                    )
                    .unwrap();
                }
                "legacy" => {
                    let mut record = standby.record;
                    record.ssh_bridge = false;
                    fs::write(
                        standby.dir.join("runtime.json"),
                        serde_json::to_vec(&record).unwrap(),
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }
        }
        let output = machine
            .command(&layout.launcher("svode"))
            .arg("--version")
            .run();
        assert_eq!(output.status.code(), Some(69), "{mode}: {output:?}");
        assert_eq!(layout.active().unwrap().dir, desktop.dir);
    }
}

#[test]
fn ordinary_gc_preserves_unexpected_project_inside_retired_immutable_payload() {
    let machine = Machine::new();
    let layout = machine.layout();
    let (bin, payload) = machine.desktop("A");
    prepare_image(&layout, &bin, &payload).unwrap();
    let old = layout.active().unwrap();
    let executable = old.server_binary().canonicalize().unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap() else {
        panic!("live Desktop");
    };
    let (next, _) = machine.desktop("B");
    replace_package_at_same_path(&bin, &next);
    prepare_image(&layout, &bin, &payload).unwrap();
    let id = reserve_idle_restart(&layout);
    let (transaction, handoff, _) = layout.publish_restart(&id, lease).unwrap();
    drop(transaction);
    let project = old.dir.join(svode_install::PAYLOAD).join("My project");
    fs::create_dir_all(project.join(".svode")).unwrap();
    fs::write(project.join(".svode/config.json"), "{}").unwrap();
    let notes = project.join("Notes.md");
    fs::write(&notes, "local edits").unwrap();
    layout.finish_restart(&id).unwrap();
    drop(handoff);
    assert_eq!(machine.svode(), "svode B --version\n");
    assert_eq!(fs::read_to_string(&notes).unwrap(), "local edits");
    fs::remove_dir_all(machine.home.join("Applications")).unwrap();
    uninstall_standalone(&layout, |_| {}).unwrap();
    assert_eq!(fs::read_to_string(notes).unwrap(), "local edits");
    assert!(project.join(".svode/config.json").is_file());
}

#[test]
fn ordinary_gc_and_uninstall_only_remove_installer_owned_generations() {
    let machine = Machine::new();
    let layout = machine.layout();
    install_standalone(&layout, &machine.archive("A"), "1.0.0").unwrap();
    let previous = layout.active().unwrap();
    let root = layout.root().join("runtimes");
    let interrupted = root.join(".staging-desktop-1.0.0-1234567890abcdef123");
    fs::create_dir_all(interrupted.join("bin")).unwrap();
    let copy = root.join(".staging-standalone-1.0.0-1234567890abcdef128");
    fs::create_dir_all(copy.join("bin")).unwrap();
    fs::create_dir(copy.join(".copying-standalone-1.0.0-1234567890abcdef128")).unwrap();
    fs::write(copy.join("bin/svode"), b"partial").unwrap();
    let files = [
        "notes",
        ".staging-my-data",
        "desktop-1.0.0-foreign",
        "standalone-1.0.0-1234567890abcdef123",
    ]
    .map(|name| {
        let dir = root.join(name);
        fs::create_dir(&dir).unwrap();
        fs::copy(previous.dir.join("runtime.json"), dir.join("runtime.json")).unwrap();
        let file = dir.join("keep.txt");
        fs::write(&file, "user file").unwrap();
        file
    });
    let unknown = [
        ".staging-desktop-1.0.0-1234567890abcdef124/notes",
        ".staging-standalone-1.0.0-1234567890abcdef125/bin/keep.txt",
        ".staging-desktop-1.0.0-1234567890abcdef126/plugins/svode/keep.txt",
        ".staging-desktop-1.0.0-1234567890abcdef127/bin/svode",
    ]
    .map(|name| {
        let file = root.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "user file").unwrap();
        file
    });
    install_standalone(&layout, &machine.archive("B"), "1.1.0").unwrap();
    assert!(!previous.dir.exists());
    assert!(!interrupted.exists());
    assert!(!copy.exists());
    assert!(files.iter().chain(&unknown).all(|file| file.is_file()));
    assert_eq!(machine.svode(), "svode B --version\n");
    uninstall_standalone(&layout, |_| {}).unwrap();
    assert!(layout.active().is_none() && layout.standalone().is_none());
    for file in files.into_iter().chain(unknown) {
        assert_eq!(fs::read_to_string(file).unwrap(), "user file");
    }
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
    let id = reserve_idle_restart(&layout);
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

#[test]
fn installation_guard_preserves_ordinary_pending_and_incomplete_stage_recovery() {
    let machine = Machine::new();
    let layout = machine.layout();
    assert!(layout.guard_ordinary_pending().is_ok());
    install_standalone(&layout, &machine.archive("A"), "1.0.0").unwrap();
    let a = layout.active().unwrap();
    let bytes = fs::read(a.dir.join("runtime.json")).unwrap();
    let orphan = layout
        .root()
        .join("runtimes/.staging-standalone-1.0.0-1234567890abcdef123");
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
    let id = reserve_idle_restart(&layout);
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
fn ordinary_removal_never_cleans_busy_or_incomplete_and_refuses_new_evidence() {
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
        fs::create_dir(layout.root().join("runtimes/incomplete")).unwrap();
    })
    .unwrap_err();
    assert_eq!(error.code, "INSTALL_LEGACY_COMPLETION_UNVERIFIED");
    assert!(layout.active_binary("svode").exists());
    assert!(layout.root().join("runtimes/incomplete").exists());
    assert_eq!(
        uninstall_standalone(&layout, |_| panic!(
            "incomplete generation must not clean clients"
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
    install_legacy_linked_desktop(&machine, &binaries, &payload);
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

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn first_open_standalone_binds_the_published_image_and_requires_exclusive_ownership() {
    let machine = Machine::new();
    let archive = machine.archive("new");
    let install = machine
        .command(Path::new("/bin/sh"))
        .args(["-c", "umask 0002; exec \"$@\"", "first-open"])
        .arg(archive.join("bin/svode-launcher"))
        .arg("install")
        .run();
    assert!(install.status.success(), "{}", stderr(&install));
    let layout = Layout::at(machine.home.canonicalize().unwrap().join(".svode"));
    assert_eq!(fs::metadata(layout.root()).unwrap().mode() & 0o777, 0o700);
    let runtime = layout.active().unwrap();
    let server = runtime.binary(SERVER_BINARY);
    let manifest = runtime.dir.join("runtime.json");
    let record: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    assert_server_alias(&runtime);
    assert_eq!(runtime.dir, layout.standalone().unwrap().dir);
    assert_eq!(machine.inspect_host(), machine.inspect_portable());
    fs::remove_dir_all(archive).unwrap();
    let (lease, image) = layout.acquire_standalone_first_open_lease(&server).unwrap();
    assert_eq!(record["imageSha256"], image);
    assert_eq!(image.len(), 64);
    assert_eq!(
        layout
            .verify_standalone_first_open_lease(&lease, &server)
            .unwrap(),
        image
    );
    assert!(layout.acquire_standalone_first_open_lease(&server).is_err());
    assert!(
        layout
            .verify_first_open_lease(&lease, &server, &runtime.dir, &image)
            .is_err()
    );

    // A serving contender may already own the installation transaction
    // while waiting for the runtime lease. Bootstrap must not wait back.
    let contender = fs::File::open(&machine.home).unwrap();
    contender.try_lock().unwrap();
    let Err(error) = layout.try_first_open_transaction(&lease) else {
        panic!("first open must refuse a contended transaction");
    };
    assert_eq!(error.code, "INSTALL_UPDATE_IN_PROGRESS");
    contender.unlock().unwrap();
    let publication = layout.try_first_open_transaction(&lease).unwrap();
    assert!(matches!(
        contender.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    assert_eq!(
        layout
            .verify_standalone_first_open_lease(&lease, &server)
            .unwrap(),
        image
    );
    assert!(!layout.root().join("pending-install.json").exists());
    drop(publication);

    // Outside publication an ordinary update can still be staged. If
    // that happens during preflight, refuse before the first mkdir.
    assert!(matches!(
        install_standalone(&layout, &machine.archive("update"), svode_install::VERSION).unwrap(),
        StandaloneInstall::Pending { .. }
    ));
    assert!(layout.try_first_open_transaction(&lease).is_err());
    assert!(
        layout
            .verify_standalone_first_open_lease(&lease, &server)
            .is_err()
    );
    drop(lease);
    assert!(layout.acquire_standalone_first_open_lease(&server).is_err());
    assert!(layout.install_status().unwrap().pending.is_some());
    assert_eq!(layout.active().unwrap().dir, runtime.dir);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn first_open_standalone_refuses_an_ambiguous_generation_or_changed_source() {
    use svode_install::LEGACY_SERVER_BINARY;
    let machine = Machine::new();
    let layout = Layout::at(machine.home.canonicalize().unwrap().join(".svode"));
    let archive = machine.archive("standalone");
    install_delivered(&layout, &archive, svode_install::VERSION).unwrap();
    let runtime = layout.active().unwrap();
    let server = runtime.binary(SERVER_BINARY);
    let manifest = runtime.dir.join("runtime.json");
    let original = fs::read(&manifest).unwrap();
    let stage = layout
        .root()
        .join("runtimes/.staging-standalone-1.0.0-1234567890abcdef123");
    fs::create_dir_all(stage.join("bin")).unwrap();
    let bytes = fs::read(runtime.binary("svode")).unwrap();
    fs::write(stage.join("bin/svode"), &bytes[..bytes.len() / 2]).unwrap();
    let (lease, image) = layout.acquire_standalone_first_open_lease(&server).unwrap();
    assert!(!stage.exists());
    let verify = || layout.verify_standalone_first_open_lease(&lease, &server);
    assert!(
        layout
            .verify_standalone_first_open_lease(&lease, &archive.join("bin").join(SERVER_BINARY))
            .is_err()
    );
    for (field, value) in [
        ("kind", "desktop".into()),
        ("binaries", "/usr/bin".into()),
        ("version", "0.0.0".into()),
        ("sshBridge", false.into()),
        ("imageSha256", "0".repeat(64).into()),
    ] {
        let mut record: Value = serde_json::from_slice(&original).unwrap();
        record[field] = value;
        fs::write(&manifest, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(verify().is_err(), "{field}");
    }
    // The old record is still a valid ordinary installation, but never
    // evidence of the immutable image required to initialize discovery.
    fs::write(&manifest, serde_json::to_vec(&runtime.record).unwrap()).unwrap();
    assert!(verify().is_err());
    assert_eq!(
        svode_install::select_installed_server(&layout).unwrap(),
        server
    );
    fs::write(&manifest, &original).unwrap();
    let partial = layout.root().join("runtimes/.staging-old");
    fs::create_dir(&partial).unwrap();
    assert!(verify().is_err());
    fs::remove_dir(&partial).unwrap();
    let foreign = layout.root().join("unknown");
    fs::write(&foreign, b"keep").unwrap();
    assert!(verify().is_err());
    assert_eq!(fs::read(&foreign).unwrap(), b"keep");
    fs::remove_file(foreign).unwrap();
    let launcher = layout.launcher("svode");
    let launcher_bytes = fs::read(&launcher).unwrap();
    let original_mode = fs::metadata(&launcher).unwrap().permissions();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o655)).unwrap();
    assert!(verify().is_err());
    assert_eq!(fs::read(&launcher).unwrap(), launcher_bytes);
    fs::set_permissions(&launcher, original_mode).unwrap();
    assert_eq!(verify().unwrap(), image);
    svode_testkit::write_executable(&launcher, b"wrong launcher").unwrap();
    assert!(verify().is_err());
    svode_testkit::write_executable(&launcher, launcher_bytes).unwrap();
    for selector in ["current", "standalone"] {
        let path = layout.root().join(selector);
        let target = fs::read_link(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(verify().is_err());
        symlink("runtimes/standalone-other", &path).unwrap();
        assert!(verify().is_err());
        fs::remove_file(&path).unwrap();
        symlink(target, path).unwrap();
    }
    let alias = runtime.binary(LEGACY_SERVER_BINARY);
    fs::remove_file(&alias).unwrap();
    symlink("svode", &alias).unwrap();
    assert!(verify().is_err());
    fs::remove_file(&alias).unwrap();
    symlink(SERVER_BINARY, alias).unwrap();
    let payload = runtime.dir.join("plugins/svode/skills/svode/SKILL.md");
    let original = fs::read(&payload).unwrap();
    fs::write(&payload, "changed").unwrap();
    assert!(verify().is_err());
    fs::write(payload, original).unwrap();
    assert_eq!(verify().unwrap(), image);
    svode_testkit::write_executable(runtime.binary("svode-mcp"), b"changed").unwrap();
    assert!(verify().is_err());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn first_open_immutable_selection_requires_exclusive_lease_and_no_prior_generation() {
    let machine = Machine::new();
    let layout = Layout::at(machine.home.canonicalize().unwrap().join(".svode"));
    let (bin, payload) = machine.desktop("A");
    let bin = bin.canonicalize().unwrap();
    let payload = payload.canonicalize().unwrap();
    let desktop = DesktopRuntime {
        binaries: &bin,
        payload: &payload,
        version: svode_install::VERSION,
    };
    let image = desktop.immutable_image_sha256().unwrap();
    // The first-open-specific prepared selection is still the same
    // immutable installation owner; fixture scripts only stand in for the
    // package image, not native source/retirement admission.
    svode_install::prepare_immutable_desktop_first_open(&layout, &desktop, &image).unwrap();
    let executable = svode_install::select_installed_server(&layout).unwrap();
    let lease = layout
        .acquire_first_open_lease(&executable, &bin, &image)
        .unwrap();
    let publication = layout.try_first_open_transaction(&lease).unwrap();
    layout
        .verify_first_open_lease(&lease, &executable, &bin, &image)
        .unwrap();
    drop(publication);
    assert!(
        layout
            .acquire_first_open_lease(&executable, &bin, &image)
            .is_err()
    );
    assert!(
        svode_install::prepare_immutable_desktop_first_open(&layout, &desktop, &image).is_err()
    );
    drop(lease);

    let orphan = layout
        .root()
        .join("runtimes/.staging-desktop-1.0.0-1234567890abcdef123");
    fs::create_dir_all(orphan.join("bin")).unwrap();
    let bytes = fs::read(bin.join("svode")).unwrap();
    fs::write(orphan.join("bin/svode"), &bytes[..bytes.len() / 2]).unwrap();
    let linked = orphan.join("bin/svode-mcp");
    symlink(bin.join("svode-mcp"), &linked).unwrap();
    assert!(
        svode_install::prepare_immutable_desktop_first_open(&layout, &desktop, &image).is_err()
    );
    assert!(linked.is_symlink());
    fs::remove_file(linked).unwrap();
    let plugin = orphan.join("plugins/svode/.claude-plugin");
    fs::create_dir_all(&plugin).unwrap();
    let manifest = fs::read(payload.join(".claude-plugin/plugin.json")).unwrap();
    let marker = orphan.join(".copying-desktop-1.0.0-1234567890abcdef123");
    fs::create_dir(&marker).unwrap();
    fs::write(plugin.join("plugin.json"), b"foreign").unwrap();
    assert!(
        svode_install::prepare_immutable_desktop_first_open(&layout, &desktop, &image).is_err()
    );
    assert_eq!(fs::read(plugin.join("plugin.json")).unwrap(), b"foreign");
    fs::remove_dir(marker).unwrap();
    fs::write(plugin.join("plugin.json"), &manifest[..manifest.len() / 2]).unwrap();
    symlink(
        SERVER_BINARY,
        orphan.join("bin").join(svode_install::LEGACY_SERVER_BINARY),
    )
    .unwrap();
    svode_install::prepare_immutable_desktop_first_open(&layout, &desktop, &image).unwrap();
    assert!(!orphan.exists());

    // Ordinary update recovery can collect incomplete staging dirs; first
    // admission must refuse rather than erasing unknown evidence.
    let partial = layout.root().join("runtimes/.staging-prior");
    fs::create_dir(&partial).unwrap();
    assert!(
        layout
            .acquire_first_open_lease(&executable, &bin, &image)
            .is_err()
    );
    assert!(
        svode_install::prepare_immutable_desktop_first_open(&layout, &desktop, &image).is_err()
    );
    assert!(partial.is_dir());
    assert_eq!(
        svode_install::select_installed_server(&layout).unwrap(),
        executable
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn passive_observation_never_creates_recovers_or_guesses_an_update() {
    use svode_install::ObservationSelection;
    let machine = Machine::new();
    let layout = machine.layout();
    assert_eq!(
        layout.observation_selection().unwrap(),
        ObservationSelection::Absent
    );
    assert!(!layout.root().exists());
    let (bin, payload) = machine.desktop("A");
    prepare_image(&layout, &bin, &payload).unwrap();
    let selected = layout.active().unwrap();
    let generation = selected
        .dir
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let selection = |waiting| ObservationSelection::Active {
        generation: generation.clone(),
        supports_observation: true,
        waiting,
    };
    assert_eq!(layout.observation_selection().unwrap(), selection(false));
    let writer = File::open(layout.root().parent().unwrap()).unwrap();
    writer.lock().unwrap();
    assert!(layout.observation_selection().is_err());
    drop(writer);
    let executable = selected.server_binary().canonicalize().unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&executable, None).unwrap() else {
        panic!("no serving lease");
    };
    let (replacement, _) = machine.desktop("B");
    replace_package_at_same_path(&bin, &replacement);
    prepare_image(&layout, &bin, &payload).unwrap();
    let journal = layout.root().join("pending-install.json");
    let before = fs::read(&journal).unwrap();
    assert_eq!(layout.observation_selection().unwrap(), selection(true));
    assert_eq!(fs::read(&journal).unwrap(), before);
    layout.reserve_restart(|_| true, || false).unwrap().unwrap();
    drop(lease);
    let retiring = fs::read(&journal).unwrap();
    assert_ne!(before, retiring);
    assert_eq!(
        layout.observation_selection().unwrap(),
        ObservationSelection::Switching
    );
    assert_eq!(fs::read(&journal).unwrap(), retiring);
    assert_eq!(layout.active().unwrap().dir, selected.dir);
}
