//! Windows-only integration tests for the single `svode-install` owner:
//! private `LockFileEx` file locks, no-delete share boundary, immutable
//! Desktop generation staging/selection, serving lease, pending updates,
//! rollback, and safe ordinary removal.
#![cfg(windows)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use svode_install::{
    DesktopRuntime, Layout, OwnedAppConfigDirectory, Ownership, PAYLOAD, RUNTIME_BINARIES,
    RuntimeKind, SERVER_BINARY, ServingBundle, StandaloneInstall, StandaloneRemoval,
    install_standalone, prepare_immutable_desktop_first_open, prepare_immutable_desktop_ownership,
    resolve_launch, select_installed_server, uninstall_standalone,
};
use tempfile::TempDir;

fn write_bundle(dir: &Path, marker: &str) -> (PathBuf, PathBuf) {
    let binaries = dir.join("bin");
    let payload = dir.join(PAYLOAD);
    fs::create_dir_all(&binaries).unwrap();
    fs::create_dir_all(payload.join(".claude-plugin")).unwrap();
    // libtest accepts --list but not --version. The ordinary launcher is
    // versioned, so it can also stand in for the server version probe.
    let self_exe = std::env::current_exe().unwrap();
    let launcher = std::env::var_os("SVODE_TEST_LAUNCHER")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_svode-launcher")));
    for name in RUNTIME_BINARIES {
        let source = match name {
            SERVER_BINARY | svode_install::LAUNCHER_BINARY => &launcher,
            _ => &self_exe,
        };
        fs::copy(source, binaries.join(format!("{name}.exe"))).unwrap();
    }
    fs::write(
        payload.join(".claude-plugin/plugin.json"),
        serde_json::json!({
            "name": "svode",
            "version": svode_install::VERSION,
            "marker": marker,
        })
        .to_string(),
    )
    .unwrap();
    (binaries, payload)
}

#[test]
fn windows_private_file_lock_blocks_competing_removal_and_protects_live_lease() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap().join(".svode");
    let layout = Layout::at(&root);

    let (bin1, payload1) = write_bundle(&temp.path().join("v1"), "v1");
    let desktop1 = DesktopRuntime {
        binaries: &bin1,
        payload: &payload1,
        version: svode_install::VERSION,
    };
    let digest1 = desktop1.immutable_image_sha256().unwrap();
    let ownership = prepare_immutable_desktop_first_open(&layout, &desktop1, &digest1).unwrap();
    assert!(matches!(ownership, Ownership::Taken { previous: None }));

    let selected1 = select_installed_server(&layout).unwrap();
    assert!(selected1.starts_with(root.join("runtimes")));
    for name in svode_install::LAUNCHERS {
        let output = Command::new(layout.launcher(name))
            .env("USERPROFILE", temp.path())
            .arg("--list")
            .output()
            .unwrap();
        assert!(output.status.success(), "{name}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("windows_private_file_lock_blocks_competing_removal")
        );
    }

    // Acquire a serving RuntimeLease (shared LockFileEx on private runtime.lock).
    let lease = match layout.serving_bundle(&selected1, None).unwrap() {
        ServingBundle::Installed(lease) => lease,
        _ => panic!("expected Installed serving bundle"),
    };

    // Sibling private lock namespace cannot be deleted while live lease holds
    // runtime.lock without FILE_SHARE_DELETE.
    let lock_dir = temp.path().canonicalize().unwrap().join(".svode-locks");
    assert!(lock_dir.is_dir());
    assert!(fs::remove_file(lock_dir.join("runtime.lock")).is_err());
    assert!(fs::remove_dir_all(&lock_dir).is_err());

    // Replacing the source with new bytes under a held lease stages a pending
    // generation without switching current or mutating the active generation.
    let (bin2, payload2) = write_bundle(&temp.path().join("v1"), "v2");
    assert_eq!(bin1, bin2);
    let desktop2 = DesktopRuntime {
        binaries: &bin2,
        payload: &payload2,
        version: svode_install::VERSION,
    };
    let digest2 = desktop2.immutable_image_sha256().unwrap();
    assert_ne!(digest1, digest2);
    let pending = prepare_immutable_desktop_ownership(&layout, &desktop2, &digest2).unwrap();
    assert!(matches!(pending, Ownership::Pending { .. }));
    assert_eq!(select_installed_server(&layout).unwrap(), selected1);

    let status = layout.install_status().unwrap();
    assert_eq!(
        status.active.as_ref().map(|r| r.kind),
        Some(RuntimeKind::Desktop)
    );
    let candidate_id = status.pending.as_ref().expect("pending update").id.clone();

    // Reserve, publish, and finish restart through the same owner.
    let reserved = layout.reserve_restart(|_| true, || false).unwrap();
    assert_eq!(reserved.as_deref(), Some(candidate_id.as_str()));
    let (transaction, handoff_lease, next_exe) =
        layout.publish_restart(&candidate_id, lease).unwrap();
    drop(transaction);
    let next_exe = next_exe.canonicalize().unwrap();
    assert_ne!(next_exe, selected1);
    let next_lease = match layout
        .serving_bundle(&next_exe, Some(&candidate_id))
        .unwrap()
    {
        ServingBundle::Installed(lease) => lease,
        _ => panic!("expected Installed serving bundle for replacement"),
    };
    drop(handoff_lease);
    layout.finish_restart(&candidate_id).unwrap();
    assert!(layout.install_status().unwrap().pending.is_none());
    assert_eq!(select_installed_server(&layout).unwrap(), next_exe);
    drop(next_lease);

    // First-open lease succeeds only when idle and matching exact selected image.
    let first_lease = layout
        .acquire_first_open_lease(&next_exe, &bin2, &digest2)
        .unwrap();
    layout
        .verify_first_open_lease(&first_lease, &next_exe, &bin2, &digest2)
        .unwrap();
    drop(first_lease);
}

#[test]
fn windows_failed_or_interrupted_restart_restores_exact_image_and_offline_standby() {
    for interrupted in [false, true] {
        let temp = TempDir::new().unwrap();
        let layout = Layout::at(temp.path().canonicalize().unwrap().join(".svode"));
        let standalone = temp.path().join("standalone");
        write_bundle(&standalone, "standalone");
        install_standalone(&layout, &standalone, svode_install::VERSION).unwrap();
        let standby = layout.standalone().unwrap();
        let origin = temp.path().join("Desktop");
        let (binaries, payload) = write_bundle(&origin, "first");
        let desktop = DesktopRuntime {
            binaries: &binaries,
            payload: &payload,
            version: svode_install::VERSION,
        };
        let first = desktop.immutable_image_sha256().unwrap();
        prepare_immutable_desktop_ownership(&layout, &desktop, &first).unwrap();
        let old = select_installed_server(&layout).unwrap();
        let ServingBundle::Installed(lease) = layout.serving_bundle(&old, None).unwrap() else {
            panic!("expected installed generation");
        };
        write_bundle(&origin, "second");
        let second = desktop.immutable_image_sha256().unwrap();
        assert_ne!(first, second);
        assert!(matches!(
            prepare_immutable_desktop_ownership(&layout, &desktop, &second).unwrap(),
            Ownership::Pending { .. }
        ));
        let id = layout.reserve_restart(|_| true, || false).unwrap().unwrap();
        let (transaction, handoff, _) = layout.publish_restart(&id, lease).unwrap();
        drop(transaction);
        assert_ne!(select_installed_server(&layout).unwrap(), old);
        assert!(layout.install_status().unwrap().pending.unwrap().restarting);
        drop(handoff);
        if !interrupted {
            layout.cancel_restart(&id, "fixture failed").unwrap();
        }
        assert!(
            layout
                .install_status()
                .unwrap()
                .pending
                .unwrap()
                .error
                .is_some()
        );
        assert_eq!(select_installed_server(&layout).unwrap(), old);
        assert_eq!(layout.standalone().unwrap().dir, standby.dir);
        let ServingBundle::Installed(lease) = layout.serving_bundle(&old, None).unwrap() else {
            panic!("expected restored generation");
        };
        fs::remove_dir_all(&origin).unwrap();
        let current = layout.active().unwrap();
        assert_eq!(
            resolve_launch(&layout, "svode").unwrap(),
            current.binary("svode")
        );
        drop(lease);
        let collision = layout.root().join("runtimes").join(format!(
            ".staging-{}",
            current.dir.file_name().unwrap().to_string_lossy()
        ));
        fs::create_dir(&collision).unwrap();
        let user_file = collision.join("keep.txt");
        fs::write(&user_file, "retained").unwrap();
        assert_eq!(
            resolve_launch(&layout, "svode").unwrap(),
            standby.binary("svode")
        );
        assert_eq!(fs::read_to_string(&user_file).unwrap(), "retained");
        assert!(current.dir.exists());
        fs::remove_dir_all(collision).unwrap();
        write_bundle(&origin, "first");
        prepare_immutable_desktop_ownership(&layout, &desktop, &first).unwrap();
        assert_eq!(layout.active().unwrap().record.kind, RuntimeKind::Desktop);
        assert!(!current.dir.exists());
        assert_eq!(layout.standalone().unwrap().dir, standby.dir);
    }
}

#[test]
fn windows_gc_retries_a_mapped_image_without_losing_its_content_proof() {
    const CHILD: &str = "SVODE_TEST_MAPPED_COMPANION";
    if std::env::var_os(CHILD).is_some() {
        std::io::stdin().read_line(&mut String::new()).unwrap();
        return;
    }

    let temp = TempDir::new().unwrap();
    let layout = Layout::at(temp.path().canonicalize().unwrap().join(".svode"));
    let prepare = |marker| {
        let (binaries, payload) = write_bundle(&temp.path().join("source"), marker);
        let desktop = DesktopRuntime {
            binaries: &binaries,
            payload: &payload,
            version: svode_install::VERSION,
        };
        let image = desktop.immutable_image_sha256().unwrap();
        prepare_immutable_desktop_ownership(&layout, &desktop, &image).unwrap();
        layout.active().unwrap()
    };

    let old = prepare("first");
    // Like a retiring server, an executable mapped into a running process
    // can still be read and hashed but cannot be removed.
    let mut mapped = Command::new(old.binary("svode"))
        .args([
            "--exact",
            "windows_gc_retries_a_mapped_image_without_losing_its_content_proof",
        ])
        .env(CHILD, "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let next = prepare("second");
    assert_ne!(old.dir, next.dir);
    assert!(mapped.try_wait().unwrap().is_none());
    assert!(mapped.wait().unwrap().success());
    for binary in RUNTIME_BINARIES {
        assert!(
            old.binary(binary).is_file(),
            "{binary} was deleted too early"
        );
    }
    let unknown = layout
        .root()
        .join("runtimes/.staging-desktop-1.0.0-1234567890abcdef123/bin/svode.exe");
    fs::create_dir_all(unknown.parent().unwrap()).unwrap();
    fs::write(&unknown, "unverified").unwrap();
    let interrupted = layout
        .root()
        .join("runtimes/.staging-desktop-1.0.0-1234567890abcdef125");
    fs::create_dir_all(interrupted.join("bin")).unwrap();
    fs::write(interrupted.join("bin/svode.exe"), b"MZ").unwrap();
    // A junction can be created without Windows developer mode. In
    // particular an empty target must not make its parent look disposable.
    let junction = temp
        .path()
        .join(".svode/runtimes/.staging-desktop-1.0.0-1234567890abcdef124");
    fs::create_dir(&junction).unwrap();
    fs::create_dir(temp.path().join("empty-target")).unwrap();
    let link = Command::new("cmd.exe")
        .current_dir(&junction)
        .args(["/d", "/c", "mklink", "/J", "bin", r"..\..\..\empty-target"])
        .output()
        .unwrap();
    assert!(link.status.success(), "{link:?}");
    let target = fs::read_link(junction.join("bin")).unwrap();
    assert_eq!(
        target.canonicalize().unwrap(),
        temp.path().join("empty-target").canonicalize().unwrap()
    );
    let current = prepare("third");
    assert!(!old.dir.exists() && !next.dir.exists());
    assert_eq!(
        select_installed_server(&layout).unwrap(),
        current.server_binary().canonicalize().unwrap()
    );
    assert!(!interrupted.exists());
    assert_eq!(fs::read_to_string(unknown).unwrap(), "unverified");
    assert_eq!(fs::read_link(junction.join("bin")).unwrap(), target);
}

#[test]
fn windows_ordinary_removal_refuses_busy_and_cleans_root_when_idle() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap().join(".svode");
    let layout = Layout::at(&root);

    let source = temp.path().join("standalone");
    write_bundle(&source, "standalone");

    let installed = install_standalone(&layout, &source, svode_install::VERSION).unwrap();
    assert!(matches!(
        installed,
        StandaloneInstall::Active { previous: None }
    ));
    let server = select_installed_server(&layout).unwrap();
    assert_eq!(
        server.file_name().and_then(|n| n.to_str()),
        Some(&format!("{SERVER_BINARY}.exe")[..])
    );

    // Busy runtime refuses ordinary removal.
    let lease = match layout.serving_bundle(&server, None).unwrap() {
        ServingBundle::Installed(lease) => lease,
        _ => panic!("expected Installed lease"),
    };
    let busy = uninstall_standalone(&layout, |_| panic!("callback must not run when busy"));
    assert_eq!(busy.unwrap_err().code, "INSTALL_RUNTIME_BUSY");
    drop(lease);

    // Idle runtime removes ~/.svode cleanly while holding exclusive locks in
    // the sibling private lock namespace.
    let mut called = false;
    let removed = uninstall_standalone(&layout, |_| {
        called = true;
    })
    .unwrap();
    assert!(called);
    assert_eq!(removed, StandaloneRemoval::Active);
    assert!(!root.exists());
}

#[test]
fn windows_owned_app_config_is_exclusive_and_rejects_invalid_selector() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let config = base.join("app.svode.desktop");
    let created = OwnedAppConfigDirectory::create_new(&config).unwrap();
    assert_eq!(created.verify().unwrap(), 0o700);
    assert!(OwnedAppConfigDirectory::create_new(&config).is_err());

    let opened = OwnedAppConfigDirectory::open(&config).unwrap();
    assert_eq!(opened.verify().unwrap(), 0o700);
    opened.normalize_controlled_legacy().unwrap();

    // Refusal-only selector check on Windows layout.
    let layout = Layout::at(base.join(".svode"));
    fs::create_dir_all(layout.root()).unwrap();
    fs::write(layout.root().join("current"), b"{}").unwrap();
    assert_eq!(
        layout.guard_ordinary_pending().unwrap_err().code,
        "INSTALL_LEGACY_COMPLETION_UNVERIFIED"
    );
}

#[test]
fn windows_replaces_a_mapped_launcher_without_stopping_the_caller() {
    const CHILD: &str = "SVODE_TEST_MAPPED_LAUNCHER";
    if std::env::var_os(CHILD).is_some() {
        std::io::stdin().read_line(&mut String::new()).unwrap();
        return;
    }
    let temp = TempDir::new().unwrap();
    let layout = Layout::at(temp.path().canonicalize().unwrap().join(".svode"));
    let prepare = |marker| {
        let (binaries, payload) = write_bundle(&temp.path().join("source"), marker);
        let desktop = DesktopRuntime {
            binaries: &binaries,
            payload: &payload,
            version: svode_install::VERSION,
        };
        prepare_immutable_desktop_ownership(
            &layout,
            &desktop,
            &desktop.immutable_image_sha256().unwrap(),
        )
        .unwrap();
    };
    prepare("first");
    for name in ["svode", "svode-mcp"] {
        let path = layout.launcher(name);
        let original = fs::read(&path).unwrap();
        fs::copy(std::env::current_exe().unwrap(), &path).unwrap();
        let mut mapped = Command::new(&path)
            .args([
                "--exact",
                "windows_replaces_a_mapped_launcher_without_stopping_the_caller",
            ])
            .env(CHILD, "1")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        prepare(name);
        assert!(mapped.try_wait().unwrap().is_none());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(mapped.wait().unwrap().success());
    }
}
