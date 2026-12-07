//! Native filesystem integration of the reserved-field B0 seal. Boot IDs
//! and current official candidate origin are fixture-only; no real reboot.

use super::*;
use std::os::unix::fs::FileExt;

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

type Offline<'a> = OfflineFixture<'a, fn(&LegacyReceiptScope) -> Result<(), InstallError>>;

fn offline<'a>(
    fixture: &'a Bootstrap,
    acquisitions: &'a AtomicUsize,
    recovered: &'a AtomicUsize,
) -> Offline<'a> {
    let mut initial = FixtureProvider::new(fixture, acquisitions, recovered);
    initial.prepare().unwrap();
    OfflineFixture {
        provider: initial,
        before: |_| Ok(()),
    }
}

fn identity(path: &Path) -> crate::ObservedIdentity {
    crate::ObservedIdentity::from(&fs::symlink_metadata(path).unwrap())
}

fn stable_snapshot(fixture: &Bootstrap) -> Vec<crate::ObservedIdentity> {
    let root = fixture.layout.root();
    let candidate = transition(fixture).candidate.unwrap();
    [
        root.to_owned(),
        root.join("bin"),
        root.join("bin/svode"),
        root.join(".legacy-retired"),
        root.join(".legacy-retired/runtime-desktop-0.0.11-abc"),
        root.join("runtimes"),
        fixture.layout.runtime_dir(&candidate.id),
    ]
    .iter()
    .map(|path| identity(path))
    .collect()
}

fn seal_value(fixture: &Bootstrap) -> String {
    let seal = transition(fixture).continuity_seal.expect("reserved field");
    assert_eq!(seal.len(), 64);
    seal
}

fn record_with_seal(fixture: &Bootstrap, value: Option<String>) -> Vec<u8> {
    let mut record = transition(fixture);
    record.continuity_seal = value;
    serde_json::to_vec(&LegacyPendingRecord {
        legacy_transition: record,
    })
    .unwrap()
}

fn leave_placeholder(
    fixture: &Bootstrap,
    provider: &mut Offline<'_>,
    b0: &crate::LegacyBootGeneration,
) {
    let mut boots = 0;
    let result = fixture.layout.advance_legacy_receipt_with_pins(
        &fixture.desktop(),
        provider,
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
    assert_eq!(seal_value(fixture), UNSEALED_CONTINUITY);
}

fn committed(
    fixture: &Bootstrap,
    provider: &mut Offline<'_>,
    b0: &crate::LegacyBootGeneration,
) -> Vec<u8> {
    assert_eq!(
        advance_fixture(fixture, provider, b0).unwrap(),
        LegacyBootBoundary::AwaitingRestart
    );
    assert_ne!(seal_value(fixture), UNSEALED_CONTINUITY);
    fs::read(fixture.journal()).unwrap()
}

fn stable_inode_equal(before: &crate::ObservedIdentity, after: &crate::ObservedIdentity) {
    assert_eq!(
        (
            before.device,
            before.inode,
            before.uid,
            before.gid,
            before.mode,
            before.links,
            before.size
        ),
        (
            after.device,
            after.inode,
            after.uid,
            after.gid,
            after.mode,
            after.links,
            after.size
        )
    );
}

fn assert_refuses(
    fixture: &Bootstrap,
    provider: &mut Offline<'_>,
    bytes: &[u8],
    boot: &crate::LegacyBootGeneration,
) {
    let before = identity(&fixture.journal());
    assert!(advance_fixture(fixture, provider, boot).is_err());
    assert_eq!(fs::read(fixture.journal()).unwrap(), bytes);
    assert_eq!(identity(&fixture.journal()), before);
    assert!(fixture.layout.guard_ordinary_pending().is_err());
    assert!(!fixture.layout.root().join("current").exists());
}

fn assert_compatibility_cannot_promote(fixture: &Bootstrap) {
    let config = fixture._home.path().join("fixture-config");
    fs::create_dir_all(&config).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o775)).unwrap();
    let before = identity(&config);
    assert_eq!(
        fixture
            .layout
            .observe_legacy_boot_boundary(|| panic!(
                "compatibility source callback must not run for actual B0"
            ))
            .unwrap_err()
            .code,
        "INSTALL_LEGACY_CONTINUITY_UNVERIFIED"
    );
    assert_eq!(
        fixture
            .layout
            .normalize_legacy_app_config_after_boot(&config, |_| panic!(
                "B1 compatibility callback must not run for actual B0"
            ))
            .unwrap_err()
            .code,
        "INSTALL_LEGACY_CONTINUITY_UNVERIFIED"
    );
    assert_eq!(identity(&config), before);
    assert_eq!(mode(&config), 0o775);
}

#[test]
fn legacy_receipt_seal_exact_field_only_and_read_only_reopens() {
    if !isolated("legacy_receipt_seal_exact_field_only_and_read_only_reopens") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = offline(&fixture, &acquisitions, &recovered);
    let original = transition(&fixture);
    let b0 = boot_generation('a');
    let mut before = None;
    assert_eq!(
        fixture
            .layout
            .advance_legacy_receipt_with_pins(
                &fixture.desktop(),
                &mut provider,
                || {
                    let record = transition(&fixture);
                    if record.continuity_seal.as_deref() == Some(UNSEALED_CONTINUITY)
                        && before.is_none()
                    {
                        before = Some((
                            fs::read(fixture.journal()).unwrap(),
                            identity(&fixture.journal()),
                            stable_snapshot(&fixture),
                        ));
                    }
                    Ok(b0.clone())
                },
                test_predecessor::verify
            )
            .unwrap(),
        LegacyBootBoundary::AwaitingRestart
    );
    let (unsealed, journal, topology) = before.unwrap();
    let sealed = fs::read(fixture.journal()).unwrap();
    assert_eq!(
        unsealed,
        record_with_seal(&fixture, Some(UNSEALED_CONTINUITY.to_owned()))
    );
    assert_eq!(
        sealed,
        record_with_seal(&fixture, Some(seal_value(&fixture)))
    );
    assert_ne!(sealed, unsealed);
    assert_eq!(unsealed.len(), sealed.len());
    stable_inode_equal(&journal, &identity(&fixture.journal()));
    assert_eq!(stable_snapshot(&fixture), topology);
    assert_retired_pending(&fixture, &original, &b0);
    let inode = identity(&fixture.journal());
    // Exact compatibility writers must not atomically replace the reserved
    // record or mutate its root once B0 has been sealed.
    let now = transition(&fixture);
    assert_compatibility_cannot_promote(&fixture);
    assert_eq!(
        fixture
            .layout
            .retire_legacy_stable_namespace(&now.binding, &now.expected_retired, || Ok(()))
            .unwrap_err()
            .code,
        "INSTALL_LEGACY_CONTINUITY_UNVERIFIED"
    );
    assert_eq!(
        fixture
            .layout
            .begin_legacy_transition_with_receipt(
                &now.binding,
                &now.expected_retired,
                &fixture.desktop(),
                &fixture.candidate.catalog,
                &fixture.candidate.compare().unwrap()
            )
            .unwrap_err()
            .code,
        "INSTALL_LEGACY_CONTINUITY_UNVERIFIED"
    );
    assert_eq!(fs::read(fixture.journal()).unwrap(), sealed);
    assert_eq!(identity(&fixture.journal()), inode);
    assert_eq!(stable_snapshot(&fixture), topology);
    // Read-only re-observation (including unrelated home changes) never
    // rewrites the journal and does not extend the supported source scope.
    fs::write(
        fixture._home.path().join("unrelated"),
        b"ordinary user data",
    )
    .unwrap();
    assert_eq!(
        advance_fixture(&fixture, &mut provider, &b0).unwrap(),
        LegacyBootBoundary::AwaitingRestart
    );
    assert_eq!(
        advance_fixture(&fixture, &mut provider, &boot_generation('b')).unwrap(),
        LegacyBootBoundary::ChangedGeneration
    );
    assert_eq!(fs::read(fixture.journal()).unwrap(), sealed);
    assert_eq!(identity(&fixture.journal()), inode);
    assert_eq!(stable_snapshot(&fixture), topology);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_receipt_seal_same_boot_placeholder_only_and_missing_field_refused() {
    if !isolated("legacy_receipt_seal_same_boot_placeholder_only_and_missing_field_refused") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = offline(&fixture, &acquisitions, &recovered);
    let b0 = boot_generation('a');
    leave_placeholder(&fixture, &mut provider, &b0);
    let raw = fs::read(fixture.journal()).unwrap();
    let topology = stable_snapshot(&fixture);
    let now = transition(&fixture);
    assert_compatibility_cannot_promote(&fixture);
    assert!(
        fixture
            .layout
            .retire_legacy_stable_namespace(&now.binding, &now.expected_retired, || Ok(()))
            .is_err()
    );
    assert_eq!(stable_snapshot(&fixture), topology);
    assert_refuses(&fixture, &mut provider, &raw, &boot_generation('b'));
    let journal = identity(&fixture.journal());
    let sealed = committed(&fixture, &mut provider, &b0);
    stable_inode_equal(&journal, &identity(&fixture.journal()));
    assert_eq!(stable_snapshot(&fixture), topology);
    assert_eq!(
        advance_fixture(&fixture, &mut provider, &boot_generation('b')).unwrap(),
        LegacyBootBoundary::ChangedGeneration
    );
    assert_eq!(fs::read(fixture.journal()).unwrap(), sealed);
    let fixture = Bootstrap::synthetic();
    let mut provider = offline(&fixture, &acquisitions, &recovered);
    leave_placeholder(&fixture, &mut provider, &b0);
    // Simulate an older compatibility B0 with no reserved field. It must
    // not be promoted into a trusted seal, even during the same boot.
    let missing = record_with_seal(&fixture, None);
    fs::write(fixture.journal(), &missing).unwrap();
    assert_refuses(&fixture, &mut provider, &missing, &b0);
    assert_refuses(&fixture, &mut provider, &missing, &boot_generation('b'));
}

#[test]
fn legacy_receipt_seal_torn_nonplaceholder_invalid_raw_never_repaired() {
    if !isolated("legacy_receipt_seal_torn_nonplaceholder_invalid_raw_never_repaired") {
        return;
    }
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let b0 = boot_generation('a');
    let fixture = Bootstrap::synthetic();
    let mut provider = offline(&fixture, &acquisitions, &recovered);
    leave_placeholder(&fixture, &mut provider, &b0);
    let bytes = fs::read(fixture.journal()).unwrap();
    let partial = record_with_seal(
        &fixture,
        Some(format!("{}{}", "a".repeat(13), "0".repeat(51))),
    );
    let offset = bytes
        .iter()
        .zip(&partial)
        .position(|(a, b)| a != b)
        .unwrap();
    // Simulate a short field-only write without repairing its remaining
    // bytes. It is valid lowercase hex but not the exact snapshot seal.
    let file = fs::OpenOptions::new()
        .write(true)
        .open(fixture.journal())
        .unwrap();
    assert_eq!(file.write_at(b"aaaaaaaaaaaaa", offset as u64).unwrap(), 13);
    file.sync_all().unwrap();
    assert_eq!(fs::read(fixture.journal()).unwrap(), partial);
    assert_refuses(&fixture, &mut provider, &partial, &b0);
    assert_refuses(&fixture, &mut provider, &partial, &boot_generation('b'));
    let fixture = Bootstrap::synthetic();
    let mut provider = offline(&fixture, &acquisitions, &recovered);
    leave_placeholder(&fixture, &mut provider, &b0);
    // A semantically equivalent but differently encoded full raw record is
    // not the generated canonical field offset eligible for in-place write.
    let raw = fs::read(fixture.journal()).unwrap();
    let mut extra = raw.clone();
    extra.extend_from_slice(b"\n");
    fs::write(fixture.journal(), &extra).unwrap();
    assert_refuses(&fixture, &mut provider, &extra, &b0);
}

#[test]
fn legacy_receipt_seal_post_write_loss_requires_fresh_unchanged_reobservation() {
    if !isolated("legacy_receipt_seal_post_write_loss_requires_fresh_unchanged_reobservation") {
        return;
    }
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let b0 = boot_generation('a');
    for change_topology in [false, true] {
        let fixture = Bootstrap::synthetic();
        let mut provider = offline(&fixture, &acquisitions, &recovered);
        let result = fixture.layout.advance_legacy_receipt_with_pins(
            &fixture.desktop(),
            &mut provider,
            || {
                let now = transition(&fixture);
                if now
                    .continuity_seal
                    .as_deref()
                    .is_some_and(|value| value != UNSEALED_CONTINUITY)
                {
                    if !change_topology {
                        return Err(interrupted());
                    }
                    // The complete field has already been flushed, but a
                    // transient old alias during the required post-write
                    // sample invalidates that exact topology forever.
                    std::thread::sleep(Duration::from_millis(20));
                    let alias = fixture.layout.root().join("current");
                    symlink("runtimes/desktop-0.0.11-abc", &alias).unwrap();
                    fs::remove_file(alias).unwrap();
                }
                Ok(b0.clone())
            },
            test_predecessor::verify,
        );
        assert!(result.is_err());
        assert_ne!(seal_value(&fixture), UNSEALED_CONTINUITY);
        let bytes = fs::read(fixture.journal()).unwrap();
        let record = identity(&fixture.journal());
        if change_topology {
            assert_refuses(&fixture, &mut provider, &bytes, &b0);
            assert_refuses(&fixture, &mut provider, &bytes, &boot_generation('b'));
        } else {
            // A durable exact complete field is not a previous API
            // success. The current owner independently revalidates it.
            assert_eq!(
                advance_fixture(&fixture, &mut provider, &b0).unwrap(),
                LegacyBootBoundary::AwaitingRestart
            );
            assert_eq!(
                advance_fixture(&fixture, &mut provider, &boot_generation('b')).unwrap(),
                LegacyBootBoundary::ChangedGeneration
            );
            assert_eq!(fs::read(fixture.journal()).unwrap(), bytes);
            assert_eq!(identity(&fixture.journal()), record);
        }
    }
}

#[test]
fn legacy_receipt_seal_refuses_returned_old_alias_and_rollback_directory() {
    if !isolated("legacy_receipt_seal_refuses_returned_old_alias_and_rollback_directory") {
        return;
    }
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let b0 = boot_generation('a');
    for recreate_alias in [true, false] {
        let fixture = Bootstrap::synthetic();
        let mut provider = offline(&fixture, &acquisitions, &recovered);
        let sealed = committed(&fixture, &mut provider, &b0);
        let root = fixture.layout.root();
        let before = stable_snapshot(&fixture);
        // The native evidence separately bounded immediate timestamp
        // granularity. These fixtures isolate exact reappearance/return.
        std::thread::sleep(Duration::from_millis(20));
        if recreate_alias {
            let alias = root.join("current");
            symlink("runtimes/desktop-0.0.11-abc", &alias).unwrap();
            fs::remove_file(&alias).unwrap();
        } else {
            let retained = root.join(".legacy-retired/runtime-desktop-0.0.11-abc");
            let moved = root.join(".legacy-retired/temporarily-moved");
            let original = identity(&retained);
            fs::rename(&retained, &moved).unwrap();
            fs::rename(&moved, &retained).unwrap();
            let after = identity(&retained);
            assert_eq!(original.inode, after.inode);
            assert_eq!(original.modified, after.modified);
            assert_ne!(original.changed, after.changed);
        }
        assert_ne!(stable_snapshot(&fixture), before);
        // The old retirement fingerprint deliberately ignores ctime and
        // can still recognize these exact restored physical locations.
        let now = transition(&fixture);
        let candidate = now.candidate.as_ref().unwrap();
        legacy_retirement::verify_locations(
            &fixture.layout,
            now.stable_retirement.as_ref().unwrap(),
            now.launcher_replacement.as_ref().unwrap(),
            &candidate.id,
            true,
        )
        .unwrap();
        assert_refuses(&fixture, &mut provider, &sealed, &b0);
        assert_refuses(&fixture, &mut provider, &sealed, &boot_generation('b'));
    }
}

#[test]
fn legacy_receipt_seal_refuses_same_inode_bytes_and_mtime_restoration() {
    if !isolated("legacy_receipt_seal_refuses_same_inode_bytes_and_mtime_restoration") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = offline(&fixture, &acquisitions, &recovered);
    let b0 = boot_generation('a');
    let sealed = committed(&fixture, &mut provider, &b0);
    let file = fixture.layout.root().join(".legacy-retired/bin/svode");
    let original = fs::read(&file).unwrap();
    let modified = fs::metadata(&file).unwrap().modified().unwrap();
    let before = identity(&file);
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&file, b"temporary different bytes").unwrap();
    fs::write(&file, &original).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
    let after = identity(&file);
    assert_eq!(before.inode, after.inode);
    assert_eq!(before.modified, after.modified);
    assert_ne!(before.changed, after.changed);
    assert_eq!(fs::read(file).unwrap(), original);
    assert_refuses(&fixture, &mut provider, &sealed, &b0);
    assert_refuses(&fixture, &mut provider, &sealed, &boot_generation('b'));
}

#[test]
fn legacy_receipt_seal_refuses_byte_identical_journal_replacement_and_unknown_paths() {
    if !isolated("legacy_receipt_seal_refuses_byte_identical_journal_replacement_and_unknown_paths")
    {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = offline(&fixture, &acquisitions, &recovered);
    let b0 = boot_generation('a');
    let sealed = committed(&fixture, &mut provider, &b0);
    provider.provider.refuse_observation = true;
    assert_refuses(&fixture, &mut provider, &sealed, &b0);
    provider.provider.refuse_observation = false;
    let original = identity(&fixture.journal());
    let replacement = fixture._home.path().join("replacement-pending");
    fs::copy(fixture.journal(), &replacement).unwrap();
    fs::rename(replacement, fixture.journal()).unwrap();
    assert_ne!(identity(&fixture.journal()).inode, original.inode);
    assert_eq!(fs::read(fixture.journal()).unwrap(), sealed);
    assert_refuses(&fixture, &mut provider, &sealed, &b0);
    assert_refuses(&fixture, &mut provider, &sealed, &boot_generation('b'));
    let fixture = Bootstrap::synthetic();
    let mut provider = offline(&fixture, &acquisitions, &recovered);
    let sealed = committed(&fixture, &mut provider, &b0);
    fs::write(fixture.layout.root().join("unknown"), b"do not touch").unwrap();
    assert_refuses(&fixture, &mut provider, &sealed, &b0);
    assert_eq!(
        fs::read(fixture.layout.root().join("unknown")).unwrap(),
        b"do not touch"
    );
}
