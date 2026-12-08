use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

fn fixture_layout(home: &Path) -> Layout {
    fs::create_dir(home).unwrap();
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
    Layout::at(home.join(".svode"))
}

fn create_root(layout: &Layout) {
    fs::create_dir(layout.root()).unwrap();
    fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o700)).unwrap();
}

fn ordinary_record(layout: &Layout, id: &str, lineage: Option<String>) -> PathBuf {
    let generation = layout.runtime_dir(id);
    fs::create_dir_all(&generation).unwrap();
    let record = RuntimeRecord {
        kind: RuntimeKind::Standalone,
        version: "0.0.11".into(),
        binaries: None,
        ssh_bridge: BUNDLE_HAS_SSH_BRIDGE,
        legacy_lineage_sha256: lineage,
    };
    let image = "a".repeat(64);
    let path = generation.join(layout::RECORD);
    fs::write(
        &path,
        layout::runtime_record_bytes(
            &record,
            record
                .legacy_lineage_sha256
                .as_ref()
                .map(|_| image.as_str()),
        )
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn begin_pending(layout: &Layout) {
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
    layout
        .begin_legacy_transition(&binding, &inventory)
        .unwrap();
}

#[test]
fn prehost_ingress_actual_native_account_checks_alternate_home() {
    // Exercise the public, no-argument production path in a child with
    // explicit alternate HOME. No process environment mutation or write
    // in the real native account's home takes place in either process.
    const EXPECTED: &str = "SVODE_TEST_PREHOST_EXPECTED_HOME";
    if let Some(expected) = std::env::var_os(EXPECTED) {
        let home = crate::effective_home().unwrap();
        assert_eq!(home, PathBuf::from(expected));
        let ambient = Layout::user().unwrap();
        assert_ne!(ambient.root(), home.join(".svode"));
        assert_eq!(
            fs::symlink_metadata(ambient.root().parent().unwrap())
                .unwrap()
                .mode()
                & 0o7777,
            0o700
        );
        let native = guard_ingress_layouts(&home, None);
        eprintln!(
            "actual effective-account baseline: {:?}",
            native.as_ref().map_err(|error| error.code)
        );
        assert_eq!(guard_effective_account_ingress(), native);
        assert!(!ambient.root().exists());

        create_root(&ambient);
        let record = ordinary_record(&ambient, "standalone-0.0.11-current", None);
        assert_eq!(guard_effective_account_ingress(), native);
        let bytes = fs::read(&record).unwrap();
        begin_pending(&ambient);
        let pending = fs::read(ambient.root().join(PENDING)).unwrap();
        assert!(guard_effective_account_ingress().is_err());
        if native.is_ok() {
            assert_eq!(
                guard_effective_account_ingress().unwrap_err().code,
                crate::host_inspection::LEGACY_TRANSITION_PENDING
            );
        }
        assert_eq!(fs::read(ambient.root().join(PENDING)).unwrap(), pending);
        assert_eq!(fs::read(&record).unwrap(), bytes);
        fs::remove_file(ambient.root().join(PENDING)).unwrap();

        let orphan = ordinary_record(&ambient, "standalone-0.0.11-orphan", Some("e".repeat(64)));
        let bytes = fs::read(&orphan).unwrap();
        assert!(guard_effective_account_ingress().is_err());
        assert_eq!(fs::read(&orphan).unwrap(), bytes);
        return;
    }

    let home = crate::effective_home().unwrap();
    let temp = tempfile::tempdir().unwrap();
    // A legacy pending fixture requires a non-shared containing directory,
    // regardless of the current user's umask. Only the alternate HOME is set.
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(
                module_path!(),
                "::prehost_ingress_actual_native_account_checks_alternate_home"
            )
            .split_once("::")
            .unwrap()
            .1,
            "--nocapture",
        ])
        .env(EXPECTED, home)
        .env("HOME", temp.path())
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn prehost_ingress_absent_clean_ordinary_and_home_project_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let native = fixture_layout(&temp.path().join("native"));
    let ambient = fixture_layout(&temp.path().join("ambient"));
    let check = || guard_ingress_layouts(native.root().parent().unwrap(), Some(ambient.clone()));
    check().unwrap();
    assert!(!native.root().exists());
    assert!(!ambient.root().exists());
    assert_eq!(
        fs::read_dir(native.root().parent().unwrap())
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        fs::read_dir(ambient.root().parent().unwrap())
            .unwrap()
            .count(),
        0
    );

    create_root(&native);
    create_root(&ambient);
    check().unwrap();
    assert_eq!(fs::read_dir(native.root()).unwrap().count(), 0);
    assert_eq!(fs::read_dir(ambient.root()).unwrap().count(), 0);

    // A Home Svode project's metadata alone is not a runtime installation.
    let config = native.root().join("config.json");
    fs::write(&config, b"project metadata").unwrap();
    check().unwrap();
    assert_eq!(fs::read(&config).unwrap(), b"project metadata");
    assert_eq!(fs::read_dir(native.root()).unwrap().count(), 1);

    let record = ordinary_record(&ambient, "standalone-0.0.11-current", None);
    let target = Path::new("runtimes/standalone-0.0.11-current");
    symlink(target, ambient.root().join("current")).unwrap();
    symlink(target, ambient.root().join("standalone")).unwrap();
    let bytes = fs::read(&record).unwrap();
    let root_before = ObservedIdentity::from(&fs::symlink_metadata(ambient.root()).unwrap());
    check().unwrap();
    assert_eq!(fs::read(&record).unwrap(), bytes);
    assert_eq!(
        ObservedIdentity::from(&fs::symlink_metadata(ambient.root()).unwrap()),
        root_before
    );

    // Ordinary pending with the existing schema retains existing recovery
    // semantics; the actual update owner handles the ordinary outcome.
    let pending = Pending {
        candidate: "standalone-0.0.11-next".into(),
        previous: Some("standalone-0.0.11-current".into()),
        standalone: Some("standalone-0.0.11-current".into()),
        phase: Phase::Waiting,
        confirmation: None,
        error: None,
        historical_restart_origin: None,
        historical_standby_adjustment: None,
    };
    ordinary_record(&ambient, &pending.candidate, None);
    let journal = ambient.root().join(PENDING);
    let pending_bytes = serde_json::to_vec(&pending).unwrap();
    fs::write(&journal, &pending_bytes).unwrap();
    check().unwrap();
    assert_eq!(fs::read(&journal).unwrap(), pending_bytes);
    assert_eq!(fs::read(&record).unwrap(), bytes);
}

#[test]
fn prehost_ingress_each_home_refuses_migration_evidence_without_effects() {
    let temp = tempfile::tempdir().unwrap();
    let native = fixture_layout(&temp.path().join("native"));
    let ambient = fixture_layout(&temp.path().join("ambient"));
    let check = || guard_ingress_layouts(native.root().parent().unwrap(), Some(ambient.clone()));
    for layout in [&native, &ambient] {
        create_root(layout);
    }
    for layout in [&native, &ambient] {
        begin_pending(layout);
        let pending = layout.root().join(PENDING);
        let bytes = fs::read(&pending).unwrap();
        assert_eq!(
            check().unwrap_err().code,
            crate::host_inspection::LEGACY_TRANSITION_PENDING
        );
        assert_eq!(fs::read(&pending).unwrap(), bytes);

        let completed = layout.root().join(COMPLETED_RECEIPT);
        fs::rename(&pending, &completed).unwrap();
        assert!(check().is_err());
        assert_eq!(fs::read(&completed).unwrap(), bytes);
        fs::remove_file(&completed).unwrap();

        let retained = layout.root().join(".legacy-retired");
        fs::create_dir(&retained).unwrap();
        assert_eq!(check().unwrap_err().code, unverified().code);
        assert!(retained.exists());
        fs::remove_dir(&retained).unwrap();

        let orphan = ordinary_record(layout, "standalone-0.0.11-orphan", Some("e".repeat(64)));
        let bytes = fs::read(&orphan).unwrap();
        assert_eq!(check().unwrap_err().code, unverified().code);
        assert_eq!(fs::read(&orphan).unwrap(), bytes);
        fs::remove_dir_all(layout.root().join(layout::RUNTIMES)).unwrap();

        check().unwrap();
        assert_eq!(fs::read_dir(layout.root()).unwrap().count(), 0);
    }
}

#[test]
fn prehost_ingress_unknown_alias_and_contended_existing_lock_refuse() {
    let temp = tempfile::tempdir().unwrap();
    let native = fixture_layout(&temp.path().join("native"));
    let ambient = fixture_layout(&temp.path().join("ambient"));
    let check = || guard_ingress_layouts(native.root().parent().unwrap(), Some(ambient.clone()));
    // Missing containing directory is not verified native root absence.
    assert!(guard_ingress_layouts(&temp.path().join("missing"), Some(ambient.clone())).is_err());
    assert!(!temp.path().join("missing").exists());
    for layout in [&native, &ambient] {
        let exclusive = layout.installation_lock().unwrap();
        assert_eq!(check().unwrap_err().code, update_in_progress().code);
        drop(exclusive);
        let shared = layout.try_shared_installation_lock().unwrap();
        check().unwrap();
        assert!(layout.try_installation_lock().unwrap().is_none());
        drop(shared);

        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        symlink(&target, layout.root()).unwrap();
        assert!(check().is_err());
        assert_eq!(fs::read_link(layout.root()).unwrap(), target);
        fs::remove_dir(&target).unwrap();
        assert!(check().is_err()); // dangling aliases are not clean absence
        fs::remove_file(layout.root()).unwrap();

        fs::write(layout.root(), b"not a directory").unwrap();
        assert!(check().is_err());
        assert_eq!(fs::read(layout.root()).unwrap(), b"not a directory");
        fs::remove_file(layout.root()).unwrap();

        create_root(layout);
        let pending = layout.root().join(PENDING);
        fs::write(&pending, b"{broken").unwrap();
        assert!(check().is_err());
        assert_eq!(fs::read(&pending).unwrap(), b"{broken");
        fs::remove_file(&pending).unwrap();

        let path = ordinary_record(layout, "standalone-0.0.11-orphan", None);
        fs::write(&path, b"{broken").unwrap();
        assert!(check().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{broken");
        fs::remove_dir_all(layout.root().join(layout::RUNTIMES)).unwrap();

        check().unwrap();
    }
    let aliased_home = temp.path().join("home-alias");
    symlink(native.root().parent().unwrap(), &aliased_home).unwrap();
    assert!(guard_ingress_layouts(&aliased_home, Some(ambient)).is_err());
    assert!(aliased_home.is_symlink());
}
