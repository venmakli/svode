//! Native refusal fixtures. A test-only rename/copy of the envelope into
//! the reserved completed slot simulates storage shapes, not a completed
//! transition, final seal, or a production completion operation.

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
