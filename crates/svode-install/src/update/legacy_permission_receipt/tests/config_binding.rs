//! Actual native metadata/descriptor fixtures for bound config targets in
//! the sealed receipt path. No real installed account config or reboot.

use super::*;
use crate::legacy_transition::LegacyConfigPresence;

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

type Offline<'a> = OfflineFixture<'a, fn(&LegacyReceiptScope) -> Result<(), InstallError>>;

fn root_home(fixture: &Bootstrap) -> &Path {
    fixture.layout.root().parent().unwrap()
}

fn offline<'a>(
    fixture: &'a Bootstrap,
    acquisitions: &'a AtomicUsize,
    recovered: &'a AtomicUsize,
    path: PathBuf,
) -> Offline<'a> {
    let mut initial = FixtureProvider::new(fixture, acquisitions, recovered);
    initial.prepare().unwrap();
    initial.config_path = path;
    OfflineFixture {
        provider: initial,
        before: |_| Ok(()),
    }
}

fn make_parent(fixture: &Bootstrap, leaf: &str) -> PathBuf {
    let parent = root_home(fixture).join(leaf);
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    parent
}

fn present(parent: &Path, mode: u32) -> PathBuf {
    let target = parent.join("app.svode.desktop");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
    target
}

fn identity(path: &Path) -> crate::ObservedIdentity {
    crate::ObservedIdentity::from(&fs::symlink_metadata(path).unwrap())
}

fn pending_snapshot(
    fixture: &Bootstrap,
) -> (Vec<u8>, crate::ObservedIdentity, crate::ObservedIdentity) {
    (
        fs::read(fixture.journal()).unwrap(),
        identity(&fixture.journal()),
        identity(fixture.layout.root()),
    )
}

fn assert_pending(
    fixture: &Bootstrap,
    snapshot: &(Vec<u8>, crate::ObservedIdentity, crate::ObservedIdentity),
) {
    assert_eq!(pending_snapshot(fixture), *snapshot);
    assert!(fixture.layout.guard_ordinary_pending().is_err());
    assert!(fixture.layout.guard_stable_retirement().is_err());
    assert!(!fixture.layout.root().join("current").exists());
}

fn seal_b0(fixture: &Bootstrap, provider: &mut Offline<'_>, b0: &crate::LegacyBootGeneration) {
    assert_eq!(
        advance_fixture(fixture, provider, b0).unwrap(),
        LegacyBootBoundary::AwaitingRestart
    );
    let now = transition(fixture);
    assert_ne!(now.continuity_seal.as_deref().unwrap(), UNSEALED_CONTINUITY);
    assert!(now.config_target.is_some());
}

#[test]
fn legacy_receipt_config_present_bound_before_seal_changed_boot_only() {
    if !isolated("legacy_receipt_config_present_bound_before_seal_changed_boot_only") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let parent = make_parent(&fixture, "config-base");
    let config = present(&parent, 0o775);
    let data = config.join("preserved-data");
    fs::write(&data, b"initial user bytes").unwrap();
    let mut provider = offline(&fixture, &acquisitions, &recovered, config.clone());
    let b0 = boot_generation('a');
    let parent_identity = identity(&parent);
    let config_identity = identity(&config);
    let mut saw_reserved = false;
    let boundary = fixture
        .layout
        .advance_legacy_receipt_with_pins(
            &fixture.desktop(),
            &mut provider,
            || {
                let record = transition(&fixture);
                if record.continuity_seal.as_deref() == Some(UNSEALED_CONTINUITY) {
                    let bound = record.config_target.unwrap();
                    assert_eq!(bound.path, config);
                    let LegacyConfigPresence::Present { parent, directory } = bound.target else {
                        panic!("present target");
                    };
                    assert_eq!(parent.physical.inode, parent_identity.inode);
                    assert_eq!(directory.physical.inode, config_identity.inode);
                    assert_eq!(parent.mode, 0o700);
                    assert_eq!(directory.mode, 0o775);
                    saw_reserved = true;
                }
                Ok(b0.clone())
            },
            test_predecessor::verify,
        )
        .unwrap();
    assert!(saw_reserved);
    assert_eq!(boundary, LegacyBootBoundary::AwaitingRestart);
    assert_eq!(mode(&config), 0o775);
    let pending = pending_snapshot(&fixture);
    assert_eq!(
        advance_fixture(&fixture, &mut provider, &b0).unwrap(),
        LegacyBootBoundary::AwaitingRestart
    );
    assert_eq!(mode(&config), 0o775);
    assert_pending(&fixture, &pending);
    // Product data is not part of B0 continuity. Ordinary data changes
    // between the two boot observations do not select a different target.
    fs::write(&data, b"user edited bytes between observations").unwrap();
    fs::create_dir(config.join("new-user-subdir")).unwrap();
    let before_data = identity(&data);
    let before = identity(&config);
    let before_parent = identity(&parent);
    let b1 = boot_generation('b');
    assert_eq!(
        advance_fixture(&fixture, &mut provider, &b1).unwrap(),
        LegacyBootBoundary::ChangedGeneration
    );
    let after = identity(&config);
    let mut expected = before;
    expected.mode &= !0o020;
    expected.changed = after.changed;
    assert_eq!(after, expected);
    assert_eq!(identity(&parent), before_parent);
    assert_eq!(identity(&data), before_data);
    assert_eq!(
        fs::read(&data).unwrap(),
        b"user edited bytes between observations"
    );
    assert!(config.join("new-user-subdir").is_dir());
    assert_pending(&fixture, &pending);
    assert_eq!(
        advance_fixture(&fixture, &mut provider, &b1).unwrap(),
        LegacyBootBoundary::ChangedGeneration
    );
    assert_eq!(identity(&config), after);
    assert_pending(&fixture, &pending);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_receipt_config_safe_original_mode_idempotent_and_no_broadening() {
    if !isolated("legacy_receipt_config_safe_original_mode_idempotent_and_no_broadening") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let parent = make_parent(&fixture, "config-base");
    let config = present(&parent, 0o700);
    let mut provider = offline(&fixture, &acquisitions, &recovered, config.clone());
    let b0 = boot_generation('a');
    seal_b0(&fixture, &mut provider, &b0);
    let pending = pending_snapshot(&fixture);
    let before = identity(&config);
    let b1 = boot_generation('b');
    assert_eq!(
        advance_fixture(&fixture, &mut provider, &b1).unwrap(),
        LegacyBootBoundary::ChangedGeneration
    );
    assert_eq!(identity(&config), before);
    // A different safe-looking mode is not the one actually bound before
    // B0; only the precise 0775 -> 0755 exception is permitted.
    fs::set_permissions(&config, fs::Permissions::from_mode(0o755)).unwrap();
    let changed = identity(&config);
    assert!(advance_fixture(&fixture, &mut provider, &b1).is_err());
    assert_eq!(identity(&config), changed);
    assert_pending(&fixture, &pending);
}

#[test]
fn legacy_receipt_config_exact_absent_and_missing_parent_never_created() {
    if !isolated("legacy_receipt_config_exact_absent_and_missing_parent_never_created") {
        return;
    }
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let b0 = boot_generation('a');
    let b1 = boot_generation('b');
    for missing_parent in [false, true] {
        let fixture = Bootstrap::synthetic();
        let ancestor = make_parent(&fixture, "config-base");
        let base = if missing_parent {
            ancestor.join("nested/missing")
        } else {
            ancestor.clone()
        };
        let config = base.join("app.svode.desktop");
        let mut provider = offline(&fixture, &acquisitions, &recovered, config.clone());
        seal_b0(&fixture, &mut provider, &b0);
        let record = transition(&fixture).config_target.unwrap();
        let LegacyConfigPresence::Absent {
            ancestor: observed,
            directory,
            missing,
        } = record.target
        else {
            panic!("absent binding");
        };
        assert_eq!(observed, ancestor);
        assert_eq!(directory.physical.inode, identity(&ancestor).inode);
        assert_eq!(
            missing,
            if missing_parent {
                vec![
                    PathBuf::from("nested"),
                    PathBuf::from("missing"),
                    PathBuf::from("app.svode.desktop"),
                ]
            } else {
                vec![PathBuf::from("app.svode.desktop")]
            }
        );
        assert!(!config.exists());
        if missing_parent {
            assert!(!base.exists());
        }
        let before = identity(&ancestor);
        let pending = pending_snapshot(&fixture);
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &b1).unwrap(),
            LegacyBootBoundary::ChangedGeneration
        );
        assert_eq!(identity(&ancestor), before);
        assert!(!config.exists());
        if missing_parent {
            assert!(!base.exists());
        }
        assert_pending(&fixture, &pending);
        // Both a newly appeared target and a newly created intermediate
        // ancestor change the exact prior absence and must refuse.
        if missing_parent {
            fs::create_dir(ancestor.join("nested")).unwrap();
        } else {
            present(&ancestor, 0o775);
        }
        assert!(advance_fixture(&fixture, &mut provider, &b1).is_err());
        if missing_parent {
            assert!(!config.exists() && !base.exists());
        } else {
            assert_eq!(mode(&config), 0o775);
        }
        assert_pending(&fixture, &pending);
    }
}

#[test]
fn legacy_receipt_config_renamed_retargeted_replaced_or_missing_identity_refuses() {
    if !isolated("legacy_receipt_config_renamed_retargeted_replaced_or_missing_identity_refuses") {
        return;
    }
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let b0 = boot_generation('a');
    let b1 = boot_generation('b');
    for variant in 0..4 {
        let fixture = Bootstrap::synthetic();
        let parent = make_parent(&fixture, "config-base");
        let config = present(&parent, 0o775);
        let other_parent = make_parent(&fixture, "other-base");
        let other = present(&other_parent, 0o775);
        let mut provider = offline(&fixture, &acquisitions, &recovered, config.clone());
        seal_b0(&fixture, &mut provider, &b0);
        let pending = pending_snapshot(&fixture);
        match variant {
            0 => provider.provider.config_path = other.clone(),
            1 => {
                fs::rename(&config, parent.join("old-config")).unwrap();
                present(&parent, 0o775);
            }
            2 => {
                let before = identity(&config);
                let saved = root_home(&fixture).join("saved-parent");
                fs::rename(&parent, &saved).unwrap();
                fs::create_dir(&parent).unwrap();
                fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
                fs::rename(saved.join("app.svode.desktop"), &config).unwrap();
                assert_eq!(identity(&config).inode, before.inode);
            }
            _ => {
                fs::rename(&config, parent.join("old-config")).unwrap();
            }
        }
        assert!(advance_fixture(&fixture, &mut provider, &b1).is_err());
        if config.exists() {
            assert_eq!(mode(&config), 0o775);
        }
        assert_eq!(mode(&other), 0o775);
        assert_pending(&fixture, &pending);
    }
}

#[test]
fn legacy_receipt_config_invalid_path_parent_mode_link_and_native_acl_refuses() {
    if !isolated("legacy_receipt_config_invalid_path_parent_mode_link_and_native_acl_refuses") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let b0 = boot_generation('a');
    let parent = make_parent(&fixture, "config-base");
    let config = present(&parent, 0o775);
    let mut provider = offline(&fixture, &acquisitions, &recovered, config.clone());
    let raw = fs::read(fixture.journal()).unwrap();
    for unsafe_mode in [0o777, 0o770, 0o1775] {
        fs::set_permissions(&config, fs::Permissions::from_mode(unsafe_mode)).unwrap();
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        assert_eq!(mode(&config), unsafe_mode);
    }
    fs::set_permissions(&config, fs::Permissions::from_mode(0o775)).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    let wrong_leaf = parent.join("app.svode.desktop.dev");
    fs::create_dir(&wrong_leaf).unwrap();
    provider.provider.config_path = wrong_leaf;
    assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
    let linked = root_home(&fixture).join("linked-parent");
    symlink(&parent, &linked).unwrap();
    provider.provider.config_path = linked.join("missing/app.svode.desktop");
    assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
    let other = make_parent(&fixture, "other-base");
    let linked_target = other.join("app.svode.desktop");
    symlink(&config, &linked_target).unwrap();
    provider.provider.config_path = linked_target;
    assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
    // Read-only negative control: a unique missing path under a foreign
    // root cannot qualify as our account-owned absent ancestor. No
    // filesystem entry is created outside the isolated fixture.
    // SAFETY: geteuid requires no arguments.
    if fs::metadata("/").unwrap().uid() != unsafe { libc::geteuid() } {
        let outside = Path::new("/").join(format!(
            "svode-config-binding-absent-{}",
            std::process::id()
        ));
        if !outside.exists() {
            provider.provider.config_path = outside.join("app.svode.desktop");
            assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
            assert!(!outside.exists());
        }
    }
    let nondir = other.join("file-as-parent");
    fs::write(&nondir, b"unrelated data").unwrap();
    provider.provider.config_path = nondir.join("app.svode.desktop");
    assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
    // Same native ACL mechanism exercised by the existing exact config
    // descriptor observer, now through its actual B0/B1 owner.
    provider.provider.config_path = config.clone();
    seal_b0(&fixture, &mut provider, &b0);
    let pending = pending_snapshot(&fixture);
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
        let mut acl = 2u32.to_le_bytes().to_vec();
        // SAFETY: choose a different named UID for the isolated native ACL.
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
        let path = CString::new(config.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid initialized ACL bytes and exact test-owned path.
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
    let mode_before = mode(&config);
    assert!(advance_fixture(&fixture, &mut provider, &boot_generation('b')).is_err());
    assert_eq!(mode(&config), mode_before);
    assert_pending(&fixture, &pending);
    assert_ne!(pending.0, raw);
}

#[test]
fn legacy_receipt_config_unsealed_missing_binding_invalid_seal_or_source_no_effect() {
    if !isolated("legacy_receipt_config_unsealed_missing_binding_invalid_seal_or_source_no_effect")
    {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let parent = make_parent(&fixture, "config-base");
    let config = present(&parent, 0o775);
    let mut provider = offline(&fixture, &acquisitions, &recovered, config.clone());
    let b0 = boot_generation('a');
    let b1 = boot_generation('b');
    let mut boots = 0;
    let result = fixture.layout.advance_legacy_receipt_with_pins(
        &fixture.desktop(),
        &mut provider,
        || {
            boots += 1;
            if boots == 3 {
                Err(interrupted())
            } else {
                Ok(b0.clone())
            }
        },
        test_predecessor::verify,
    );
    assert_eq!(result.unwrap_err().code, "FIXTURE_INTERRUPTED");
    let reserved = transition(&fixture);
    assert!(reserved.config_target.is_some());
    assert_eq!(
        reserved.continuity_seal.as_deref(),
        Some(UNSEALED_CONTINUITY)
    );
    let pending = pending_snapshot(&fixture);
    assert!(advance_fixture(&fixture, &mut provider, &b1).is_err());
    assert_eq!(mode(&config), 0o775);
    assert_pending(&fixture, &pending);
    seal_b0(&fixture, &mut provider, &b0);
    let pending = pending_snapshot(&fixture);
    provider.provider.wrong_account = true;
    assert!(advance_fixture(&fixture, &mut provider, &b1).is_err());
    provider.provider.wrong_account = false;
    provider.provider.wrong_host = true;
    assert!(advance_fixture(&fixture, &mut provider, &b1).is_err());
    provider.provider.wrong_host = false;
    provider.provider.refuse_observation = true;
    assert!(advance_fixture(&fixture, &mut provider, &b1).is_err());
    provider.provider.refuse_observation = false;
    assert_eq!(mode(&config), 0o775);
    assert_pending(&fixture, &pending);
    // An older prepared B0 with missing binding is not auto-promoted;
    // even a syntactically valid seal value cannot authorize another path.
    let mut record = transition(&fixture);
    record.config_target = None;
    let missing = serde_json::to_vec(&LegacyPendingRecord {
        legacy_transition: record,
    })
    .unwrap();
    fs::write(fixture.journal(), &missing).unwrap();
    let missing_pending = pending_snapshot(&fixture);
    assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
    assert!(advance_fixture(&fixture, &mut provider, &b1).is_err());
    assert_pending(&fixture, &missing_pending);
    assert_eq!(mode(&config), 0o775);
    let fixture = Bootstrap::synthetic();
    let parent = make_parent(&fixture, "config-base");
    let config = present(&parent, 0o775);
    let mut provider = offline(&fixture, &acquisitions, &recovered, config.clone());
    seal_b0(&fixture, &mut provider, &b0);
    let mut record = transition(&fixture);
    record.continuity_seal = Some("f".repeat(64));
    let wrong = serde_json::to_vec(&LegacyPendingRecord {
        legacy_transition: record,
    })
    .unwrap();
    fs::write(fixture.journal(), &wrong).unwrap();
    let invalid = pending_snapshot(&fixture);
    assert!(advance_fixture(&fixture, &mut provider, &b1).is_err());
    assert_eq!(mode(&config), 0o775);
    assert_pending(&fixture, &invalid);
}

#[test]
fn legacy_receipt_config_replacement_during_fresh_boot_sample_refuses_before_effect() {
    if !isolated("legacy_receipt_config_replacement_during_fresh_boot_sample_refuses_before_effect")
    {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let parent = make_parent(&fixture, "config-base");
    let config = present(&parent, 0o775);
    let old = parent.join("prior-config");
    let mut provider = offline(&fixture, &acquisitions, &recovered, config.clone());
    let b0 = boot_generation('a');
    let b1 = boot_generation('b');
    seal_b0(&fixture, &mut provider, &b0);
    let pending = pending_snapshot(&fixture);
    let previous = identity(&config);
    let result = fixture.layout.advance_legacy_receipt_with_pins(
        &fixture.desktop(),
        &mut provider,
        || {
            // The held exact directory is no longer selected by the resolved
            // path. The new same-named directory must not be repaired either.
            fs::rename(&config, &old).unwrap();
            present(&parent, 0o775);
            Ok(b1.clone())
        },
        test_predecessor::verify,
    );
    assert!(result.is_err());
    assert_eq!(identity(&old).inode, previous.inode);
    assert_eq!(mode(&old), 0o775);
    assert_eq!(mode(&config), 0o775);
    assert_pending(&fixture, &pending);
    assert!(advance_fixture(&fixture, &mut provider, &b1).is_err());
    assert_pending(&fixture, &pending);
}

#[test]
fn legacy_receipt_config_post_mode_lost_readback_keeps_pending_exact_retry() {
    if !isolated("legacy_receipt_config_post_mode_lost_readback_keeps_pending_exact_retry") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let parent = make_parent(&fixture, "config-base");
    let config = present(&parent, 0o775);
    let data = config.join("preserved");
    fs::write(&data, b"configuration bytes").unwrap();
    let mut provider = offline(&fixture, &acquisitions, &recovered, config.clone());
    let b0 = boot_generation('a');
    let b1 = boot_generation('b');
    seal_b0(&fixture, &mut provider, &b0);
    let pending = pending_snapshot(&fixture);
    let before = identity(&config);
    let data_before = identity(&data);
    let parent_before = identity(&parent);
    let result = fixture.layout.advance_legacy_receipt_with_pins(
        &fixture.desktop(),
        &mut provider,
        || {
            if mode(&config) == 0o755 {
                Err(interrupted())
            } else {
                Ok(b1.clone())
            }
        },
        test_predecessor::verify,
    );
    assert_eq!(result.unwrap_err().code, "FIXTURE_INTERRUPTED");
    let safe = identity(&config);
    assert_eq!(mode(&config), 0o755);
    assert_eq!(safe.inode, before.inode);
    assert_eq!(identity(&data), data_before);
    assert_eq!(identity(&parent), parent_before);
    assert_pending(&fixture, &pending);
    assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
    assert_eq!(mode(&config), 0o755);
    assert_eq!(
        advance_fixture(&fixture, &mut provider, &b1).unwrap(),
        LegacyBootBoundary::ChangedGeneration
    );
    assert_eq!(identity(&config), safe);
    assert_eq!(fs::read(&data).unwrap(), b"configuration bytes");
    assert_pending(&fixture, &pending);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}
