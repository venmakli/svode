//! Native classifier refusal and exact initial completion fixtures. The
//! classifier-only cases simulate storage shapes; the final-owner cases
//! exercise the actual same-inode move and reserved-field seal.

use super::*;
use crate::LegacyReceiptAdvance;
use crate::legacy_transition::LegacyCompletion;
use crate::update::legacy_completion::{COMPLETED_RECEIPT, JournalClassification};
use crate::{resolve_launch, take_desktop_ownership, uninstall_standalone};

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

fn advance(
    fixture: &Bootstrap,
    provider: &mut impl LegacyConfigTargetProvider,
    generation: char,
) -> Result<LegacyReceiptAdvance, InstallError> {
    fixture.layout.advance_selected_receipt_with_pins(
        &fixture.desktop(),
        provider,
        || Ok(boot_generation(generation)),
        test_predecessor::verify,
    )
}

fn prepare<'a>(
    fixture: &'a Bootstrap,
    acquisitions: &'a AtomicUsize,
    recovered: &'a AtomicUsize,
) -> FixtureProvider<'a> {
    let mut provider = FixtureProvider::new(fixture, acquisitions, recovered);
    provider.prepare().unwrap();
    provider
}

fn completed(fixture: &Bootstrap) -> PathBuf {
    fixture.layout.root().join(COMPLETED_RECEIPT)
}

fn record_bytes(record: LegacyTransition) -> Vec<u8> {
    serde_json::to_vec(&PendingJournal::Legacy(Box::new(LegacyPendingRecord {
        legacy_transition: record,
    })))
    .unwrap()
}

fn candidate_record(fixture: &Bootstrap, record: &LegacyTransition) -> PathBuf {
    fixture
        .layout
        .runtime_dir(&record.candidate.as_ref().unwrap().id)
        .join(layout::RECORD)
}

fn stage_candidate(fixture: &Bootstrap) -> Runtime {
    let record = transition(fixture);
    fixture
        .layout
        .prepare_legacy_candidate(
            &record.binding,
            &record.expected_retired,
            &fixture.desktop(),
        )
        .unwrap()
}

fn assert_denied(fixture: &Bootstrap) {
    assert!(fixture.layout.guard_ordinary_pending().is_err());
    assert!(resolve_launch(&fixture.layout, "svode").is_err());
    assert!(fixture.layout.install_status().is_err());
    assert!(fixture.layout.inspect_installation().is_err());
    assert!(fixture.layout.apply_idle_update().is_err());
    assert!(
        fixture
            .layout
            .reserve_restart(|_| panic!("pending"), || panic!("pending"))
            .is_err()
    );
    assert!(
        fixture
            .layout
            .serving_bundle(&fixture.bin.join(crate::SERVER_BINARY), None)
            .is_err()
    );
    assert!(take_desktop_ownership(&fixture.layout, &fixture.desktop()).is_err());
    assert!(uninstall_standalone(&fixture.layout, |_| panic!("no removal callback")).is_err());
    assert!(fixture.layout.remove_pending().is_err());
}

fn classify_completed(fixture: &Bootstrap) -> Result<JournalClassification, InstallError> {
    fixture
        .layout
        .classify_installation_journal(&File::open(fixture.layout.root()).unwrap())
}

#[test]
fn legacy_completion_lineage_bound_before_stage_and_reserved_before_b0() {
    if !isolated("legacy_completion_lineage_bound_before_stage_and_reserved_before_b0") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let old = fs::read(fixture.active.join(layout::RECORD)).unwrap();
    assert!(!String::from_utf8_lossy(&old).contains("legacyLineageSha256"));
    assert!(fixture.layout.guard_ordinary_pending().is_ok());

    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    let initial = transition(&fixture);
    let lineage = initial
        .migration_lineage_sha256
        .clone()
        .expect("bound in original receipt");
    assert_eq!(lineage.len(), 64);
    assert!(initial.candidate.is_none());
    assert!(initial.completion.is_none());
    assert!(resolve_launch(&fixture.layout, "svode").is_err());
    let runtime = stage_candidate(&fixture);
    let staged = transition(&fixture);
    assert_eq!(staged.migration_lineage_sha256.as_ref(), Some(&lineage));
    assert_eq!(staged.catalog_receipt, initial.catalog_receipt);
    assert_eq!(
        runtime.record.legacy_lineage_sha256.as_ref(),
        Some(&lineage)
    );
    let path = candidate_record(&fixture, &staged);
    let bytes = fs::read(&path).unwrap();
    assert_eq!(
        bytes,
        layout::runtime_record_bytes(&runtime.record, runtime.image_sha256.as_deref()).unwrap()
    );
    assert_eq!(fs::read(fixture.active.join(layout::RECORD)).unwrap(), old);
    assert_eq!(
        advance(&fixture, &mut provider, 'a').unwrap(),
        LegacyReceiptAdvance::AwaitingRestart
    );
    let b0 = transition(&fixture);
    assert_eq!(b0.completion, Some(LegacyCompletion::reserved()));
    assert_ne!(b0.continuity_seal.as_deref(), Some(UNSEALED_CONTINUITY));
    assert_eq!(b0.migration_lineage_sha256.as_ref(), Some(&lineage));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(
        advance(&fixture, &mut provider, 'b').unwrap(),
        LegacyReceiptAdvance::PreparedSelected
    );
    let b1 = transition(&fixture);
    assert_eq!(b1.completion, b0.completion);
    assert_eq!(b1.migration_lineage_sha256, b0.migration_lineage_sha256);
    assert_eq!(b1.catalog_receipt, initial.catalog_receipt);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert!(!completed(&fixture).exists());
    assert_denied(&fixture);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_completion_lineage_changed_record_or_old_schema_never_retrofit() {
    if !isolated("legacy_completion_lineage_changed_record_or_old_schema_never_retrofit") {
        return;
    }
    for case in [
        "candidate-lineage",
        "receipt-lineage",
        "old-b0",
        "old-receipt",
    ] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = prepare(&fixture, &acquisitions, &recovered);
        let runtime = stage_candidate(&fixture);
        let mut record = transition(&fixture);
        match case {
            "candidate-lineage" => {
                let mut altered = runtime.record.clone();
                altered.legacy_lineage_sha256 = Some("f".repeat(64));
                let path = candidate_record(&fixture, &record);
                fs::write(
                    path,
                    layout::runtime_record_bytes(&altered, runtime.image_sha256.as_deref())
                        .unwrap(),
                )
                .unwrap();
            }
            "receipt-lineage" => {
                record.migration_lineage_sha256 = Some("f".repeat(64));
                fs::write(fixture.journal(), record_bytes(record)).unwrap();
            }
            "old-receipt" => {
                record.migration_lineage_sha256 = None;
                fs::write(fixture.journal(), record_bytes(record)).unwrap();
            }
            "old-b0" => {
                advance(&fixture, &mut provider, 'a').unwrap();
                record = transition(&fixture);
                record.completion = None;
                fs::write(fixture.journal(), record_bytes(record)).unwrap();
            }
            _ => unreachable!(),
        }
        let before = fs::read(fixture.journal()).unwrap();
        let path = runtime.dir.join(layout::RECORD);
        let runtime_bytes = fs::read(&path).unwrap();
        let current_before = fs::read_link(fixture.layout.root().join("current")).ok();
        assert!(advance(&fixture, &mut provider, 'b').is_err(), "{case}");
        assert!(provider.prepare().is_err(), "{case}");
        assert_eq!(fs::read(fixture.journal()).unwrap(), before);
        assert_eq!(fs::read(&path).unwrap(), runtime_bytes);
        assert_eq!(
            fs::read_link(fixture.layout.root().join("current")).ok(),
            current_before
        );
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
        assert!(!completed(&fixture).exists());
    }
}

#[test]
fn legacy_completion_lost_pending_with_orphan_lineaged_candidate_blocks_official_provider() {
    if !isolated(
        "legacy_completion_lost_pending_with_orphan_lineaged_candidate_blocks_official_provider",
    ) {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    let runtime = stage_candidate(&fixture);
    assert!(runtime.record.legacy_lineage_sha256.is_some());
    // Simulate loss before retirement and selection: no retired directory
    // or current lineage yet, but the untouched orphan record is evidence.
    fs::remove_file(fixture.journal()).unwrap();
    assert!(!fixture.layout.root().join(".legacy-retired").exists());
    let current = fs::read_link(fixture.layout.root().join("current")).unwrap();
    let path = runtime.dir.join(layout::RECORD);
    let bytes = fs::read(&path).unwrap();
    assert_denied(&fixture);
    assert!(provider.prepare().is_err());
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    assert!(!fixture.journal().exists());
    assert_eq!(
        fs::read_link(fixture.layout.root().join("current")).unwrap(),
        current
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn legacy_completion_lost_receipt_or_unknown_retirement_artifact_blocks_first_acquisition() {
    if !isolated(
        "legacy_completion_lost_receipt_or_unknown_retirement_artifact_blocks_first_acquisition",
    ) {
        return;
    }
    for artifact in [
        ".legacy-retired",
        ".legacy-selection-unknown",
        ".legacy-completed.json.extra",
    ] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        let path = fixture.layout.root().join(artifact);
        fs::create_dir(&path).unwrap();
        let current = fs::read_link(fixture.layout.root().join("current")).unwrap();
        assert_denied(&fixture);
        assert!(provider.prepare().is_err());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 0);
        assert!(path.is_dir());
        assert!(!fixture.journal().exists());
        assert_eq!(
            fs::read_link(fixture.layout.root().join("current")).unwrap(),
            current
        );
    }
}

#[test]
fn legacy_completion_valid_local_completed_shapes_remain_blocked_and_offline() {
    if !isolated("legacy_completion_valid_local_completed_shapes_remain_blocked_and_offline") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    advance(&fixture, &mut provider, 'a').unwrap();
    advance(&fixture, &mut provider, 'b').unwrap();
    let record = transition(&fixture);
    let current = fs::read_link(fixture.layout.root().join("current")).unwrap();
    let path = completed(&fixture);
    fs::rename(fixture.journal(), &path).unwrap(); // fixture only
    let inode = fs::symlink_metadata(&path).unwrap().ino();
    for fields in [
        LegacyCompletion::reserved(),
        LegacyCompletion {
            decision: "d".repeat(64),
            ..LegacyCompletion::reserved()
        },
        LegacyCompletion {
            decision: "d".repeat(64),
            final_seal: "f".repeat(64),
            ..LegacyCompletion::reserved()
        },
        LegacyCompletion {
            decision: "d".repeat(64),
            final_seal: "f".repeat(64),
            historical_authorization: "a".repeat(64),
        },
    ] {
        let mut local = record.clone();
        local.completion = Some(fields);
        let bytes = record_bytes(local);
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            classify_completed(&fixture).unwrap(),
            JournalClassification::PreparedCompleted
        ));
        assert_denied(&fixture);
        assert!(provider.prepare().is_err());
        assert!(advance(&fixture, &mut provider, 'b').is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), inode);
        assert!(!fixture.journal().exists());
        assert_eq!(
            fs::read_link(fixture.layout.root().join("current")).unwrap(),
            current
        );
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }
    // A completed slot which disappears is still not a fresh transition.
    fs::remove_file(&path).unwrap();
    assert_denied(&fixture);
    assert!(provider.prepare().is_err());
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_completion_both_foreign_malformed_and_ambiguous_slots_refuse() {
    if !isolated("legacy_completion_both_foreign_malformed_and_ambiguous_slots_refuse") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    advance(&fixture, &mut provider, 'a').unwrap();
    advance(&fixture, &mut provider, 'b').unwrap();
    let bytes = fs::read(fixture.journal()).unwrap();
    let path = completed(&fixture);
    fs::copy(fixture.journal(), &path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(classify_completed(&fixture).is_err()); // both names
    assert_denied(&fixture);
    assert!(provider.prepare().is_err());
    assert_eq!(fs::read(fixture.journal()).unwrap(), bytes);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    fs::remove_file(&path).unwrap();
    fs::remove_file(fixture.journal()).unwrap();

    let foreign = Bootstrap::synthetic();
    let foreign_acquisitions = AtomicUsize::new(0);
    let foreign_recovered = AtomicUsize::new(0);
    let mut foreign_provider =
        FixtureProvider::new(&foreign, &foreign_acquisitions, &foreign_recovered);
    let foreign_path = completed(&foreign);
    fs::write(&foreign_path, &bytes).unwrap();
    fs::set_permissions(&foreign_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(classify_completed(&foreign).is_err());
    assert_denied(&foreign);
    assert!(foreign_provider.prepare().is_err());
    assert_eq!(foreign_acquisitions.load(Ordering::SeqCst), 0);
    assert_eq!(fs::read(&foreign_path).unwrap(), bytes);

    for malformed in [
        b"{broken".as_slice(),
        b"{}".as_slice(),
        b"{\"legacy_transition\":null}".as_slice(),
    ] {
        fs::write(&path, malformed).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(classify_completed(&fixture).is_err());
        assert_denied(&fixture);
        assert!(provider.prepare().is_err());
        assert_eq!(fs::read(&path).unwrap(), malformed);
    }
    let oversized = File::create(&path).unwrap();
    oversized
        .set_len(MAX_PENDING_JOURNAL_BYTES as u64 + 1)
        .unwrap();
    drop(oversized);
    assert!(classify_completed(&fixture).is_err());
    assert!(provider.prepare().is_err());
    assert_eq!(
        fs::metadata(&path).unwrap().len(),
        MAX_PENDING_JOURNAL_BYTES as u64 + 1
    );
    fs::remove_file(&path).unwrap();
    let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: only the fixture's private temporary path.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert!(classify_completed(&fixture).is_err());
    assert!(provider.prepare().is_err());
    fs::remove_file(&path).unwrap();

    fs::write(&path, &bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(classify_completed(&fixture).is_err());
    assert!(provider.prepare().is_err());
    assert_eq!(mode(&path), 0o644);
    fs::remove_file(&path).unwrap();
    symlink(&foreign_path, &path).unwrap();
    assert!(classify_completed(&fixture).is_err());
    assert!(provider.prepare().is_err());
    assert!(path.is_symlink());
    fs::remove_file(&path).unwrap();
    // Both fixture roots are on the temporary native filesystem.
    let other_link = fixture
        .layout
        .root()
        .parent()
        .unwrap()
        .join("shared-receipt");
    fs::write(&other_link, &bytes).unwrap();
    fs::set_permissions(&other_link, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&other_link, &path).unwrap();
    assert!(classify_completed(&fixture).is_err());
    assert!(provider.prepare().is_err());
    assert_eq!(fs::read(&other_link).unwrap(), bytes);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_completion_matching_layout_but_wrong_current_lineage_record_or_path_refuses() {
    if !isolated(
        "legacy_completion_matching_layout_but_wrong_current_lineage_record_or_path_refuses",
    ) {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    advance(&fixture, &mut provider, 'a').unwrap();
    advance(&fixture, &mut provider, 'b').unwrap();
    let record = transition(&fixture);
    fs::rename(fixture.journal(), completed(&fixture)).unwrap(); // fixture only
    let path = candidate_record(&fixture, &record);
    let runtime = fixture.layout.active().unwrap();
    let before = fs::read(&path).unwrap();
    for altered in [
        RuntimeRecord {
            legacy_lineage_sha256: None,
            ..runtime.record.clone()
        },
        RuntimeRecord {
            legacy_lineage_sha256: Some("f".repeat(64)),
            ..runtime.record.clone()
        },
        RuntimeRecord {
            binaries: Some(PathBuf::from("/wrong/desktop")),
            ..runtime.record.clone()
        },
    ] {
        let bytes =
            layout::runtime_record_bytes(&altered, runtime.image_sha256.as_deref()).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(classify_completed(&fixture).is_err());
        assert_denied(&fixture);
        assert!(provider.prepare().is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    fs::write(&path, &before).unwrap();
    assert!(matches!(
        classify_completed(&fixture).unwrap(),
        JournalClassification::PreparedCompleted
    ));
    let current = fixture.layout.root().join("current");
    fs::remove_file(&current).unwrap();
    symlink("runtimes/desktop-wrong", &current).unwrap();
    assert!(classify_completed(&fixture).is_err());
    assert_denied(&fixture);
    assert!(provider.prepare().is_err());
    assert_eq!(
        fs::read_link(&current).unwrap(),
        Path::new("runtimes/desktop-wrong")
    );
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_completion_unknown_or_unbounded_metadata_never_assumes_lineage_absence() {
    if !isolated("legacy_completion_unknown_or_unbounded_metadata_never_assumes_lineage_absence") {
        return;
    }
    for case in [
        "oversize",
        "invalid",
        "null-lineage",
        "symlink-record",
        "extra-runtimes",
        "extra-root",
        "external-current",
    ] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        let path = fixture.active.join(layout::RECORD);
        match case {
            "oversize" => fs::write(&path, vec![b' '; 65 * 1024]).unwrap(),
            "invalid" => fs::write(&path, b"{broken").unwrap(),
            "null-lineage" => {
                let mut raw: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                raw["legacyLineageSha256"] = serde_json::Value::Null;
                fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
            }
            "symlink-record" => {
                let renamed = fixture
                    .layout
                    .root()
                    .parent()
                    .unwrap()
                    .join("external-record");
                fs::rename(&path, &renamed).unwrap();
                symlink(&renamed, &path).unwrap();
            }
            "extra-runtimes" => {
                for index in 0..129 {
                    fs::create_dir(
                        fixture
                            .layout
                            .root()
                            .join(layout::RUNTIMES)
                            .join(format!(".staging-test-{index}")),
                    )
                    .unwrap();
                }
            }
            "extra-root" => {
                for index in 0..257 {
                    fs::write(fixture.layout.root().join(format!("unknown-{index}")), b"").unwrap();
                }
            }
            "external-current" => {
                let current = fixture.layout.root().join("current");
                fs::remove_file(&current).unwrap();
                symlink(&fixture.active, &current).unwrap();
            }
            _ => unreachable!(),
        }
        assert_denied(&fixture);
        assert!(provider.prepare().is_err());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 0);
        assert!(!fixture.journal().exists());
    }
}

// The remaining fixtures exercise the actual initial completion owner, not
// a test-created completed shape. A returned success is still refusal-only.
fn finish(
    fixture: &Bootstrap,
    provider: &mut impl LegacyConfigTargetProvider,
    generation: char,
) -> Result<(), InstallError> {
    fixture.layout.complete_legacy_receipt_with_pins(
        &fixture.desktop(),
        provider,
        || Ok(boot_generation(generation)),
        test_predecessor::verify,
    )
}

fn identity(path: &Path) -> crate::ObservedIdentity {
    crate::ObservedIdentity::from(&fs::symlink_metadata(path).unwrap())
}

fn snapshot(path: &Path) -> (Vec<u8>, crate::ObservedIdentity) {
    (fs::read(path).unwrap(), identity(path))
}

fn completed_record(fixture: &Bootstrap) -> LegacyTransition {
    let record: LegacyPendingRecord =
        serde_json::from_slice(&fs::read(completed(fixture)).unwrap()).unwrap();
    record.legacy_transition
}

fn select(fixture: &Bootstrap, provider: &mut impl LegacyConfigTargetProvider) {
    assert_eq!(
        advance(fixture, provider, 'a').unwrap(),
        LegacyReceiptAdvance::AwaitingRestart
    );
    assert_eq!(
        advance(fixture, provider, 'b').unwrap(),
        LegacyReceiptAdvance::PreparedSelected
    );
}

#[test]
fn legacy_completion_final_exact_native_move_and_read_only_reopen() {
    if !isolated("legacy_completion_final_exact_native_move_and_read_only_reopen") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    fs::create_dir(&provider.config_path).unwrap();
    fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(finish(&fixture, &mut provider, 'b').is_err()); // not selected
    select(&fixture, &mut provider);
    let selected = transition(&fixture);
    let journal = snapshot(&fixture.journal());
    let root = identity(fixture.layout.root());
    let current = identity(&fixture.layout.root().join("current"));
    let candidate = snapshot(&candidate_record(&fixture, &selected));
    let config = identity(&provider.config_path);

    finish(&fixture, &mut provider, 'b').unwrap();
    assert!(!fixture.journal().exists());
    let after = snapshot(&completed(&fixture));
    let mut expected_identity = journal.1;
    expected_identity.modified = after.1.modified;
    expected_identity.changed = after.1.changed;
    assert_eq!(expected_identity, after.1);
    let now_root = identity(fixture.layout.root());
    let mut expected_root = root;
    expected_root.modified = now_root.modified;
    expected_root.changed = now_root.changed;
    assert_eq!(expected_root, now_root);
    assert_eq!(journal.0.len(), after.0.len());
    assert_eq!(identity(&fixture.layout.root().join("current")), current);
    assert_eq!(snapshot(&candidate_record(&fixture, &selected)), candidate);
    assert_eq!(identity(&provider.config_path), config);
    let original = selected.clone();
    let mut sealed = completed_record(&fixture);
    let fields = sealed.completion.as_ref().unwrap();
    assert_ne!(fields.decision, UNSEALED_CONTINUITY);
    assert_ne!(fields.final_seal, UNSEALED_CONTINUITY);
    assert_eq!(fields.historical_authorization, UNSEALED_CONTINUITY);
    sealed.completion = original.completion.clone();
    assert_eq!(sealed, original);
    assert_eq!(record_bytes(sealed), journal.0);

    assert!(matches!(
        classify_completed(&fixture).unwrap(),
        JournalClassification::PreparedCompleted
    ));
    assert_denied(&fixture);
    assert!(provider.prepare().is_err());
    assert!(advance(&fixture, &mut provider, 'b').is_err());
    finish(&fixture, &mut provider, 'b').unwrap();
    assert_eq!(snapshot(&completed(&fixture)), after);
    assert_eq!(identity(fixture.layout.root()), now_root);
    assert_eq!(identity(&fixture.layout.root().join("current")), current);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    assert!(recovered.load(Ordering::SeqCst) > 0);
}

#[test]
fn legacy_completion_final_exact_decision_no_effect_retry() {
    if !isolated("legacy_completion_final_exact_decision_no_effect_retry") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    fs::create_dir(&provider.config_path).unwrap();
    fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o775)).unwrap();
    select(&fixture, &mut provider);
    let before = snapshot(&fixture.journal());
    let root = identity(fixture.layout.root());
    let mut offline = OfflineFixture {
        provider,
        before: |scope: &LegacyReceiptScope| {
            assert!(
                scope
                    .old_executables()
                    .contains(&fixture.layout.root().join("current/bin/svode"))
            );
            if transition(&fixture).completion.unwrap().decision != UNSEALED_CONTINUITY {
                return Err(interrupted());
            }
            Ok(())
        },
    };
    assert!(finish(&fixture, &mut offline, 'b').is_err());
    let durable = snapshot(&fixture.journal());
    let decision = transition(&fixture).completion.unwrap();
    assert_ne!(decision.decision, UNSEALED_CONTINUITY);
    assert_eq!(decision.final_seal, UNSEALED_CONTINUITY);
    assert_eq!(before.1.inode, durable.1.inode);
    assert_eq!(before.0.len(), durable.0.len());
    assert_eq!(identity(fixture.layout.root()), root);
    assert!(!completed(&fixture).exists());

    let mut provider = offline.provider;
    for boot in ['a', 'c'] {
        assert!(finish(&fixture, &mut provider, boot).is_err());
    }
    provider.wrong_host = true;
    assert!(finish(&fixture, &mut provider, 'b').is_err());
    provider.wrong_host = false;
    provider.wrong_account = true;
    assert!(finish(&fixture, &mut provider, 'b').is_err());
    provider.wrong_account = false;
    provider.refuse_observation = true;
    assert!(finish(&fixture, &mut provider, 'b').is_err());
    provider.refuse_observation = false;
    fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(finish(&fixture, &mut provider, 'b').is_err());
    assert_eq!(mode(&provider.config_path), 0o775); // no repeat repair
    fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(snapshot(&fixture.journal()), durable);
    assert_eq!(identity(fixture.layout.root()), root);
    assert!(advance(&fixture, &mut provider, 'b').is_err());
    finish(&fixture, &mut provider, 'b').unwrap();
    assert_eq!(
        completed_record(&fixture).completion.unwrap().decision,
        decision.decision
    );
    assert_eq!(identity(&completed(&fixture)).inode, before.1.inode);
    assert_denied(&fixture);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_completion_final_known_move_without_seal_never_adopts() {
    if !isolated("legacy_completion_final_known_move_without_seal_never_adopts") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    select(&fixture, &mut provider);
    let before = identity(&fixture.journal());
    let mut offline = OfflineFixture {
        provider,
        before: |_: &LegacyReceiptScope| {
            if completed(&fixture).exists() {
                return Err(interrupted());
            }
            Ok(())
        },
    };
    assert!(finish(&fixture, &mut offline, 'b').is_err());
    assert!(!fixture.journal().exists());
    assert_eq!(identity(&completed(&fixture)).inode, before.inode);
    let fields = completed_record(&fixture).completion.unwrap();
    assert_ne!(fields.decision, UNSEALED_CONTINUITY);
    assert_eq!(fields.final_seal, UNSEALED_CONTINUITY);
    let gap = snapshot(&completed(&fixture));
    let root = identity(fixture.layout.root());
    assert_denied(&fixture);
    let mut provider = offline.provider;
    assert!(finish(&fixture, &mut provider, 'b').is_err());
    assert!(finish(&fixture, &mut provider, 'c').is_err());
    assert!(provider.prepare().is_err());
    assert_eq!(snapshot(&completed(&fixture)), gap);
    assert_eq!(identity(fixture.layout.root()), root);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_completion_final_lost_readback_reopens_exact_seal_only() {
    if !isolated("legacy_completion_final_lost_readback_reopens_exact_seal_only") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    select(&fixture, &mut provider);
    let mut offline = OfflineFixture {
        provider,
        before: |_: &LegacyReceiptScope| {
            if completed(&fixture).exists()
                && completed_record(&fixture).completion.unwrap().final_seal != UNSEALED_CONTINUITY
            {
                return Err(interrupted());
            }
            Ok(())
        },
    };
    assert!(finish(&fixture, &mut offline, 'b').is_err());
    let sealed = snapshot(&completed(&fixture));
    let root = identity(fixture.layout.root());
    assert_ne!(
        completed_record(&fixture).completion.unwrap().final_seal,
        UNSEALED_CONTINUITY
    );
    let mut provider = offline.provider;
    assert!(finish(&fixture, &mut provider, 'a').is_err());
    assert!(finish(&fixture, &mut provider, 'c').is_err());
    provider.refuse_observation = true;
    assert!(finish(&fixture, &mut provider, 'b').is_err());
    provider.refuse_observation = false;
    finish(&fixture, &mut provider, 'b').unwrap();
    assert_denied(&fixture);
    assert_eq!(snapshot(&completed(&fixture)), sealed);
    assert_eq!(identity(fixture.layout.root()), root);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_completion_final_pending_unknown_foreign_or_old_schema_refuses() {
    if !isolated("legacy_completion_final_pending_unknown_foreign_or_old_schema_refuses") {
        return;
    }
    for case in [
        "partial-decision",
        "forged-decision",
        "invalid-selection",
        "old-schema",
        "foreign-destination",
        "both",
        "transient-root",
    ] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = prepare(&fixture, &acquisitions, &recovered);
        select(&fixture, &mut provider);
        let mut record = transition(&fixture);
        match case {
            "partial-decision" => record
                .completion
                .as_mut()
                .unwrap()
                .decision
                .replace_range(..2, "aa"),
            "forged-decision" => record.completion.as_mut().unwrap().decision = "f".repeat(64),
            "invalid-selection" => {
                record.selection.as_mut().unwrap().selection_seal = "f".repeat(64)
            }
            "old-schema" => record.completion = None,
            "foreign-destination" => fs::write(completed(&fixture), b"foreign").unwrap(),
            "both" => fs::copy(fixture.journal(), completed(&fixture))
                .map(|_| ())
                .unwrap(),
            "transient-root" => {
                let path = fixture.layout.root().join("transient");
                std::thread::sleep(Duration::from_millis(2));
                fs::write(&path, b"").unwrap();
                fs::remove_file(path).unwrap();
            }
            _ => unreachable!(),
        }
        if !["foreign-destination", "both", "transient-root"].contains(&case) {
            record.validate().unwrap();
            fs::write(fixture.journal(), record_bytes(record)).unwrap();
        }
        let pending = snapshot(&fixture.journal());
        let root = identity(fixture.layout.root());
        let maybe_completed = completed(&fixture)
            .exists()
            .then(|| snapshot(&completed(&fixture)));
        assert!(finish(&fixture, &mut provider, 'b').is_err(), "{case}");
        assert!(provider.prepare().is_err());
        assert_denied(&fixture);
        assert_eq!(snapshot(&fixture.journal()), pending, "{case}");
        assert_eq!(identity(fixture.layout.root()), root, "{case}");
        assert_eq!(
            completed(&fixture)
                .exists()
                .then(|| snapshot(&completed(&fixture))),
            maybe_completed,
            "{case}"
        );
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn legacy_completion_final_postmove_transient_topology_and_source_refuse() {
    if !isolated("legacy_completion_final_postmove_transient_topology_and_source_refuse") {
        return;
    }
    for case in ["root", "current", "source", "config", "known-live", "boot"] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = prepare(&fixture, &acquisitions, &recovered);
        fs::create_dir(&provider.config_path).unwrap();
        let config_path = provider.config_path.clone();
        select(&fixture, &mut provider);
        let before = identity(&fixture.journal());
        let mut changed = false;
        let mut offline = OfflineFixture {
            provider,
            before: |_: &LegacyReceiptScope| {
                if !completed(&fixture).exists() || changed {
                    return Ok(());
                }
                changed = true;
                std::thread::sleep(Duration::from_millis(2));
                match case {
                    "root" => {
                        let path = fixture.layout.root().join("transient");
                        fs::write(&path, b"").unwrap();
                        fs::remove_file(path).unwrap();
                    }
                    "current" => {
                        let current = fixture.layout.root().join("current");
                        let tmp = fixture.layout.root().join("transient");
                        fs::rename(&current, &tmp).unwrap();
                        fs::rename(&tmp, &current).unwrap();
                    }
                    "source" => fs::write(
                        fixture.bin.join(crate::SERVER_BINARY),
                        b"changed native source",
                    )
                    .unwrap(),
                    "config" => {
                        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o775))
                            .unwrap()
                    }
                    "known-live" => return Err(interrupted()),
                    "boot" => {}
                    _ => unreachable!(),
                }
                Ok(())
            },
        };
        let result = fixture.layout.complete_legacy_receipt_with_pins(
            &fixture.desktop(),
            &mut offline,
            || {
                Ok(boot_generation(
                    if case == "boot" && completed(&fixture).exists() {
                        'c'
                    } else {
                        'b'
                    },
                ))
            },
            test_predecessor::verify,
        );
        assert!(result.is_err(), "{case}");
        assert!(completed(&fixture).exists(), "{case}");
        assert_eq!(identity(&completed(&fixture)).inode, before.inode);
        assert_eq!(
            completed_record(&fixture).completion.unwrap().final_seal,
            UNSEALED_CONTINUITY,
            "{case}"
        );
        let gap = snapshot(&completed(&fixture));
        let mut provider = offline.provider;
        assert!(finish(&fixture, &mut provider, 'b').is_err(), "{case}");
        assert_eq!(snapshot(&completed(&fixture)), gap);
        assert_denied(&fixture);
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn legacy_completion_final_reopen_rejects_changed_proofs_and_native_topology() {
    if !isolated("legacy_completion_final_reopen_rejects_changed_proofs_and_native_topology") {
        return;
    }
    for case in [
        "decision",
        "selection",
        "final",
        "history",
        "replacement",
        "both",
        "missing",
        "root",
        "current",
        "config",
        "source",
        "retired",
    ] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = prepare(&fixture, &acquisitions, &recovered);
        fs::create_dir(&provider.config_path).unwrap();
        select(&fixture, &mut provider);
        finish(&fixture, &mut provider, 'b').unwrap();
        let mut record = completed_record(&fixture);
        let leaf = completed(&fixture);
        match case {
            "decision" => record.completion.as_mut().unwrap().decision = "f".repeat(64),
            "selection" => record.selection.as_mut().unwrap().selection_seal = "f".repeat(64),
            "final" => {
                let seal = &mut record.completion.as_mut().unwrap().final_seal;
                let changed = if seal.starts_with('0') { "1" } else { "0" };
                seal.replace_range(..1, changed);
            }
            "history" => {
                record.completion.as_mut().unwrap().historical_authorization = "f".repeat(64)
            }
            "replacement" => {
                let bytes = fs::read(&leaf).unwrap();
                let old = fixture.layout.root().parent().unwrap().join("receipt-old");
                fs::rename(&leaf, old).unwrap();
                fs::write(&leaf, bytes).unwrap();
                fs::set_permissions(&leaf, fs::Permissions::from_mode(0o600)).unwrap();
            }
            "both" => fs::copy(&leaf, fixture.journal()).map(|_| ()).unwrap(),
            "missing" => fs::remove_file(&leaf).unwrap(),
            "root" => {
                let tmp = fixture.layout.root().join("transient");
                std::thread::sleep(Duration::from_millis(2));
                fs::write(&tmp, b"").unwrap();
                fs::remove_file(tmp).unwrap()
            }
            "current" => {
                let current = fixture.layout.root().join("current");
                let tmp = fixture.layout.root().join("transient");
                std::thread::sleep(Duration::from_millis(2));
                fs::rename(&current, &tmp).unwrap();
                fs::rename(&tmp, &current).unwrap();
            }
            "config" => {
                fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o775))
                    .unwrap()
            }
            "source" => fs::write(
                fixture.bin.join(crate::SERVER_BINARY),
                b"changed native source",
            )
            .unwrap(),
            "retired" => {
                let tmp = fixture.layout.root().join(".legacy-retired/transient");
                fs::write(&tmp, b"").unwrap();
                fs::remove_file(tmp).unwrap();
            }
            _ => unreachable!(),
        }
        if ["decision", "selection", "final", "history"].contains(&case) {
            fs::write(&leaf, record_bytes(record)).unwrap();
        }
        let after = leaf.exists().then(|| snapshot(&leaf));
        let root = identity(fixture.layout.root());
        assert!(finish(&fixture, &mut provider, 'b').is_err(), "{case}");
        assert!(provider.prepare().is_err(), "{case}");
        assert_denied(&fixture);
        assert_eq!(leaf.exists().then(|| snapshot(&leaf)), after, "{case}");
        assert_eq!(identity(fixture.layout.root()), root, "{case}");
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn legacy_completion_final_late_transient_after_seal_never_reseals() {
    if !isolated("legacy_completion_final_late_transient_after_seal_never_reseals") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    select(&fixture, &mut provider);
    let changed = std::cell::Cell::new(false);
    let mut offline = OfflineFixture {
        provider,
        before: |_: &LegacyReceiptScope| {
            if !changed.get()
                && completed(&fixture).exists()
                && completed_record(&fixture).completion.unwrap().final_seal != UNSEALED_CONTINUITY
            {
                changed.set(true);
                std::thread::sleep(Duration::from_millis(2));
                let temporary = fixture.layout.root().join("transient");
                fs::write(&temporary, b"").unwrap();
                fs::remove_file(temporary).unwrap();
            }
            Ok(())
        },
    };
    // A native topology change after the seal write makes even a valid
    // looking, fsynced field untrustworthy. Never refresh the seal.
    assert!(finish(&fixture, &mut offline, 'b').is_err());
    assert!(changed.get());
    let sealed = snapshot(&completed(&fixture));
    let root = identity(fixture.layout.root());
    assert_ne!(
        completed_record(&fixture).completion.unwrap().final_seal,
        UNSEALED_CONTINUITY
    );
    let mut provider = offline.provider;
    assert!(finish(&fixture, &mut provider, 'b').is_err());
    assert_denied(&fixture);
    assert_eq!(snapshot(&completed(&fixture)), sealed);
    assert_eq!(identity(fixture.layout.root()), root);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}
