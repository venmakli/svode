//! Native classifier refusal and exact initial completion fixtures. The
//! classifier-only cases simulate storage shapes; the final-owner cases
//! exercise the actual same-inode move and reserved-field seal.

use super::*;
use crate::LegacyReceiptAdvance;
use crate::legacy_transition::LegacyCompletion;
use crate::update::legacy_completion::{COMPLETED_RECEIPT, JournalClassification};
use crate::{resolve_launch, take_desktop_ownership, uninstall_standalone};

mod failed_standby;
mod failed_standby_writer;
mod gc_inventory;
mod restart_transfer;
mod standalone_author;
mod standalone_pending;
mod standby;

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
        let claimed_history = fields.historical_authorization != UNSEALED_CONTINUITY;
        local.completion = Some(fields);
        let bytes = record_bytes(local);
        fs::write(&path, &bytes).unwrap();
        if claimed_history {
            assert!(classify_completed(&fixture).is_err());
        } else {
            assert!(matches!(
                classify_completed(&fixture).unwrap(),
                JournalClassification::PreparedCompleted
            ));
        }
        assert!(fixture.layout.guard_prehost_ingress().is_err());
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

fn portable_refusal(fixture: &Bootstrap, expected: &str) {
    use crate::host_inspection::{HostInstallation, can_deliver, install_offer};
    let mut shell = Command::new("/bin/sh")
        .arg("-s")
        .env_clear()
        .env("HOME", fixture.layout.root().parent().unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    shell
        .stdin
        .take()
        .unwrap()
        .write_all(crate::portable_inspection::SCRIPT.as_bytes())
        .unwrap();
    let output = shell.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let report = crate::portable_inspection::parse(&output.stdout).unwrap();
    assert!(
        matches!(&report.installation, HostInstallation::Unknown { code, .. } if code == expected),
        "{report:?}"
    );
    assert!(!can_deliver(&report));
    assert_eq!(install_offer(&report, "9.0.0"), None);
}

#[test]
fn portable_refusal_native_pending_orphan_completed_and_retired_receipts() {
    if !isolated("portable_refusal_native_pending_orphan_completed_and_retired_receipts") {
        return;
    }
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let fixture = Bootstrap::synthetic();
    let _provider = prepare(&fixture, &acquisitions, &recovered);
    let runtime = stage_candidate(&fixture);
    assert!(runtime.record.legacy_lineage_sha256.is_some());
    let journal = snapshot(&fixture.journal());
    let candidate = snapshot(&runtime.dir.join(layout::RECORD));
    let current = identity(&fixture.layout.root().join("current"));
    let root = identity(fixture.layout.root());
    portable_refusal(&fixture, "INSTALL_LEGACY_TRANSITION_PENDING");
    assert_eq!(snapshot(&fixture.journal()), journal);
    assert_eq!(identity(fixture.layout.root()), root);
    fs::remove_file(fixture.journal()).unwrap();
    assert!(!fixture.layout.root().join(".legacy-retired").exists());
    assert!(!completed(&fixture).exists());
    portable_refusal(&fixture, "INSTALL_LEGACY_COMPLETION_UNVERIFIED");
    assert_eq!(snapshot(&runtime.dir.join(layout::RECORD)), candidate);
    assert_eq!(identity(&fixture.layout.root().join("current")), current);
    let staged = runtime.dir.with_file_name(format!(
        ".staging-{}",
        runtime.dir.file_name().unwrap().to_str().unwrap()
    ));
    fs::rename(&runtime.dir, &staged).unwrap();
    portable_refusal(&fixture, "INSTALL_LEGACY_COMPLETION_UNVERIFIED");
    assert_eq!(snapshot(&staged.join(layout::RECORD)), candidate);
    assert!(!fixture.journal().exists());
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);

    let fixture = Bootstrap::synthetic();
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    fs::create_dir(&provider.config_path).unwrap();
    fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o775)).unwrap();
    select(&fixture, &mut provider);
    finish(&fixture, &mut provider, 'b').unwrap();
    let sealed = snapshot(&completed(&fixture));
    let selection = identity(&fixture.layout.root().join("current"));
    let retired_path = fixture.layout.root().join(".legacy-retired");
    let retired = identity(&retired_path);
    let root = identity(fixture.layout.root());
    portable_refusal(&fixture, "INSTALL_LEGACY_COMPLETION_UNVERIFIED");
    assert_eq!(snapshot(&completed(&fixture)), sealed);
    assert_eq!(identity(&retired_path), retired);
    assert_eq!(identity(&fixture.layout.root().join("current")), selection);
    assert_eq!(identity(fixture.layout.root()), root);
    fs::remove_file(completed(&fixture)).unwrap();
    portable_refusal(&fixture, "INSTALL_LEGACY_COMPLETION_UNVERIFIED");
    assert_eq!(identity(&retired_path), retired);
    assert_eq!(identity(&fixture.layout.root().join("current")), selection);
    assert!(!completed(&fixture).exists());
    assert!(!fixture.journal().exists());
    assert_eq!(acquisitions.load(Ordering::SeqCst), 2);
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

fn authorize_history(
    fixture: &Bootstrap,
    provider: &mut impl LegacyConfigTargetProvider,
    generation: char,
) -> Result<(), InstallError> {
    fixture.layout.authorize_legacy_history_with_pins(
        &fixture.desktop(),
        provider,
        || Ok(boot_generation(generation)),
        test_predecessor::verify,
    )
}

#[test]
fn legacy_history_exact_native_field_only_same_or_later_boot() {
    if !isolated("legacy_history_exact_native_field_only_same_or_later_boot") {
        return;
    }
    for generation in ['b', 'c'] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = prepare(&fixture, &acquisitions, &recovered);
        fs::create_dir(&provider.config_path).unwrap();
        fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o775)).unwrap();
        select(&fixture, &mut provider);
        finish(&fixture, &mut provider, 'b').unwrap();
        let leaf = completed(&fixture);
        let original = completed_record(&fixture);
        let before = snapshot(&leaf);
        let root = identity(fixture.layout.root());
        let current = identity(&fixture.layout.root().join("current"));
        let config = identity(&provider.config_path);
        let candidate = snapshot(&candidate_record(&fixture, &original));

        if generation == 'c' {
            assert!(finish(&fixture, &mut provider, generation).is_err());
        }
        authorize_history(&fixture, &mut provider, generation).unwrap();
        let after = snapshot(&leaf);
        let mut historical = completed_record(&fixture);
        assert_ne!(
            historical
                .completion
                .as_ref()
                .unwrap()
                .historical_authorization,
            UNSEALED_CONTINUITY
        );
        historical
            .completion
            .as_mut()
            .unwrap()
            .historical_authorization = UNSEALED_CONTINUITY.to_owned();
        assert_eq!(historical, original);
        assert_eq!(record_bytes(historical), before.0);
        let mut physical = before.1;
        physical.modified = after.1.modified;
        physical.changed = after.1.changed;
        assert_eq!(physical, after.1);
        assert_eq!(identity(fixture.layout.root()), root);
        assert_eq!(identity(&fixture.layout.root().join("current")), current);
        assert_eq!(identity(&provider.config_path), config);
        assert_eq!(snapshot(&candidate_record(&fixture, &original)), candidate);
        assert!(matches!(
            classify_completed(&fixture).unwrap(),
            JournalClassification::PreparedHistorical(_)
        ));
        assert!(fixture.layout.guard_prehost_ingress().is_err());
        assert_denied(&fixture);
        assert!(provider.prepare().is_err());
        assert!(finish(&fixture, &mut provider, 'b').is_err());
        authorize_history(&fixture, &mut provider, 'd').unwrap();
        assert_eq!(snapshot(&leaf), after);
        assert_eq!(identity(fixture.layout.root()), root);
        assert!(!fixture.journal().exists());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn legacy_history_lost_ack_read_only_exact_receipt() {
    if !isolated("legacy_history_lost_ack_read_only_exact_receipt") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    select(&fixture, &mut provider);
    finish(&fixture, &mut provider, 'b').unwrap();
    let root = identity(fixture.layout.root());
    let before = identity(&completed(&fixture));
    let mut offline = OfflineFixture {
        provider,
        before: |_: &LegacyReceiptScope| {
            if completed_record(&fixture)
                .completion
                .unwrap()
                .historical_authorization
                != UNSEALED_CONTINUITY
            {
                return Err(interrupted());
            }
            Ok(())
        },
    };
    assert!(authorize_history(&fixture, &mut offline, 'c').is_err());
    assert_ne!(
        completed_record(&fixture)
            .completion
            .unwrap()
            .historical_authorization,
        UNSEALED_CONTINUITY
    );
    let sealed = snapshot(&completed(&fixture));
    assert_eq!(sealed.1.inode, before.inode);
    assert_eq!(identity(fixture.layout.root()), root);
    let mut provider = offline.provider;
    authorize_history(&fixture, &mut provider, 'd').unwrap();
    assert_eq!(snapshot(&completed(&fixture)), sealed);
    assert_eq!(identity(fixture.layout.root()), root);
    assert_denied(&fixture);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_history_later_boot_refuses_invalid_initial_final_chain_or_source() {
    if !isolated("legacy_history_later_boot_refuses_invalid_initial_final_chain_or_source") {
        return;
    }
    for case in [
        "pending",
        "missing",
        "both",
        "foreign",
        "replaced",
        "broken-final",
        "unsealed",
        "torn-history",
        "recorded-b0",
        "recorded-b1",
        "stale-b0",
        "wrong-platform",
        "zero",
        "wrong-host",
        "wrong-account",
        "known-live",
        "root",
        "current",
        "config",
        "source",
    ] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = prepare(&fixture, &acquisitions, &recovered);
        fs::create_dir(&provider.config_path).unwrap();
        select(&fixture, &mut provider);
        if case != "pending" {
            finish(&fixture, &mut provider, 'b').unwrap();
        }
        let leaf = completed(&fixture);
        let mut boot = boot_generation('c');
        match case {
            "pending" => {}
            "missing" => fs::remove_file(&leaf).unwrap(),
            "both" => {
                fs::copy(&leaf, fixture.journal()).unwrap();
            }
            "foreign" => fs::write(&leaf, b"foreign").unwrap(),
            "replaced" => {
                let bytes = fs::read(&leaf).unwrap();
                fs::rename(&leaf, fixture.layout.root().parent().unwrap().join("old")).unwrap();
                fs::write(&leaf, bytes).unwrap();
                fs::set_permissions(&leaf, fs::Permissions::from_mode(0o600)).unwrap();
            }
            "broken-final" | "unsealed" | "torn-history" | "recorded-b0" | "recorded-b1" => {
                let mut record = completed_record(&fixture);
                match case {
                    "broken-final" => {
                        record.completion.as_mut().unwrap().final_seal = "f".repeat(64)
                    }
                    "unsealed" => {
                        record.completion.as_mut().unwrap().final_seal =
                            UNSEALED_CONTINUITY.to_owned()
                    }
                    "torn-history" => record
                        .completion
                        .as_mut()
                        .unwrap()
                        .historical_authorization
                        .replace_range(..2, "aa"),
                    "recorded-b0" | "recorded-b1" => record
                        .selection
                        .as_mut()
                        .unwrap()
                        .activation_intent
                        .replace_range(
                            ..64,
                            &if case == "recorded-b0" {
                                "a".repeat(64)
                            } else {
                                "f".repeat(64)
                            },
                        ),
                    _ => unreachable!(),
                }
                fs::write(&leaf, record_bytes(record)).unwrap();
            }
            "stale-b0" => boot = boot_generation('a'),
            "wrong-platform" => {
                boot.platform = match boot.platform {
                    crate::LegacyBootPlatform::Linux => crate::LegacyBootPlatform::Macos,
                    crate::LegacyBootPlatform::Macos => crate::LegacyBootPlatform::Linux,
                }
            }
            "zero" => boot.generation_sha256 = UNSEALED_CONTINUITY.to_owned(),
            "wrong-host" => provider.wrong_host = true,
            "wrong-account" => provider.wrong_account = true,
            "known-live" => provider.refuse_observation = true,
            "root" => {
                let tmp = fixture.layout.root().join("transient");
                std::thread::sleep(Duration::from_millis(2));
                fs::write(&tmp, b"").unwrap();
                fs::remove_file(tmp).unwrap();
            }
            "current" => {
                let current = fixture.layout.root().join("current");
                fs::remove_file(&current).unwrap();
                symlink(&fixture.active, current).unwrap();
            }
            "config" => {
                fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o775))
                    .unwrap()
            }
            "source" => fs::write(fixture.bin.join(crate::SERVER_BINARY), b"changed").unwrap(),
            _ => unreachable!(),
        }
        let root = identity(fixture.layout.root());
        let journal = leaf.exists().then(|| snapshot(&leaf));
        assert!(
            fixture
                .layout
                .authorize_legacy_history_with_pins(
                    &fixture.desktop(),
                    &mut provider,
                    || Ok(boot.clone()),
                    test_predecessor::verify,
                )
                .is_err(),
            "{case}"
        );
        assert_eq!(identity(fixture.layout.root()), root, "{case}");
        assert_eq!(leaf.exists().then(|| snapshot(&leaf)), journal, "{case}");
        assert_denied(&fixture);
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn legacy_history_prepared_read_of_later_owned_same_lineage_generation() {
    if !isolated("legacy_history_prepared_read_of_later_owned_same_lineage_generation") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    select(&fixture, &mut provider);
    finish(&fixture, &mut provider, 'b').unwrap();
    authorize_history(&fixture, &mut provider, 'b').unwrap();
    let receipt = snapshot(&completed(&fixture));
    let previous = fixture.layout.active().unwrap();
    let previous_root = identity(fixture.layout.root());

    // Simulate a later ordinary authorized topology in this isolated
    // fixture only; the real ordinary writers still refuse every effect.
    fs::write(
        fixture.bin.join(crate::SERVER_BINARY),
        b"later copied image",
    )
    .unwrap();
    let image = fixture.desktop().immutable_image_sha256().unwrap();
    let mut record = previous.record.clone();
    record.version = "0.0.13".into();
    let next = fixture
        .layout
        .create_runtime(
            &record,
            Some(&image),
            layout::RuntimeDirectoryMode::Owned,
            |dir| {
                crate::image::fill(
                    dir,
                    &fixture.bin,
                    &fixture.payload,
                    &image,
                    layout::RuntimeDirectoryMode::Owned,
                )
            },
        )
        .unwrap();
    fixture.layout.activate(&next).unwrap();
    fs::remove_dir_all(previous.dir).unwrap();
    fs::remove_dir_all(&fixture.bin).unwrap(); // old package no longer exists
    assert_ne!(identity(fixture.layout.root()), previous_root);
    assert!(authorize_history(&fixture, &mut provider, 'c').is_err()); // initial final proof no longer holds
    assert!(matches!(
        classify_completed(&fixture).unwrap(),
        JournalClassification::PreparedHistorical(_)
    ));
    assert_eq!(snapshot(&completed(&fixture)), receipt);
    assert_denied(&fixture);

    // No selected source substitution, missing lineage, foreign standby
    // or pending effect can be treated as historical evidence.
    let manifest = next.dir.join(layout::RECORD);
    let manifest_bytes = fs::read(&manifest).unwrap();
    let mut foreign = record.clone();
    foreign.legacy_lineage_sha256 = Some("f".repeat(64));
    for altered in [
        foreign,
        RuntimeRecord {
            legacy_lineage_sha256: None,
            ..record
        },
    ] {
        fs::write(
            &manifest,
            layout::runtime_record_bytes(&altered, Some(&image)).unwrap(),
        )
        .unwrap();
        assert!(classify_completed(&fixture).is_err());
    }
    fs::write(&manifest, manifest_bytes).unwrap();
    assert!(matches!(
        classify_completed(&fixture).unwrap(),
        JournalClassification::PreparedHistorical(_)
    ));
    let unknown = fixture.layout.root().join("unexpected");
    fs::write(&unknown, b"").unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::remove_file(unknown).unwrap();
    fs::copy(completed(&fixture), fixture.journal()).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::remove_file(fixture.journal()).unwrap();
    fs::write(next.binary(crate::SERVER_BINARY), b"corrupted").unwrap();
    assert!(classify_completed(&fixture).is_err());
    assert_denied(&fixture);
    assert_eq!(snapshot(&completed(&fixture)), receipt);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_history_prepared_read_rejects_changed_or_replaced_receipt() {
    if !isolated("legacy_history_prepared_read_rejects_changed_or_replaced_receipt") {
        return;
    }
    for case in [
        "history",
        "final",
        "decision",
        "replacement",
        "missing",
        "root-copy",
        "retired",
        "launcher",
        "original-record",
    ] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = prepare(&fixture, &acquisitions, &recovered);
        select(&fixture, &mut provider);
        finish(&fixture, &mut provider, 'b').unwrap();
        authorize_history(&fixture, &mut provider, 'c').unwrap();
        let leaf = completed(&fixture);
        match case {
            "history" | "final" | "decision" => {
                let mut record = completed_record(&fixture);
                let completion = record.completion.as_mut().unwrap();
                let field = match case {
                    "history" => &mut completion.historical_authorization,
                    "final" => &mut completion.final_seal,
                    "decision" => &mut completion.decision,
                    _ => unreachable!(),
                };
                let changed = if field.starts_with('0') { "1" } else { "0" };
                field.replace_range(..1, changed);
                fs::write(&leaf, record_bytes(record)).unwrap();
            }
            "replacement" => {
                let bytes = fs::read(&leaf).unwrap();
                fs::rename(&leaf, fixture.layout.root().parent().unwrap().join("old")).unwrap();
                fs::write(&leaf, bytes).unwrap();
                fs::set_permissions(&leaf, fs::Permissions::from_mode(0o600)).unwrap();
            }
            "missing" => fs::remove_file(&leaf).unwrap(),
            "root-copy" => {
                // Same inode moved under a new path is not the original physical layout.
                let other = fixture.layout.root().parent().unwrap().join("other");
                fs::rename(fixture.layout.root(), &other).unwrap();
                assert!(
                    Layout::at(&other)
                        .classify_installation_journal(&File::open(&other).unwrap())
                        .is_err()
                );
                fs::rename(&other, fixture.layout.root()).unwrap();
                continue;
            }
            "retired" => fs::remove_dir_all(fixture.layout.root().join(".legacy-retired")).unwrap(),
            "original-record" => {
                let runtime = fixture.layout.active().unwrap();
                let record = RuntimeRecord {
                    binaries: Some(PathBuf::from("/other/desktop")),
                    ..runtime.record
                };
                fs::write(
                    runtime.dir.join(layout::RECORD),
                    layout::runtime_record_bytes(&record, runtime.image_sha256.as_deref()).unwrap(),
                )
                .unwrap();
            }
            "launcher" => {
                fs::write(fixture.layout.root().join("bin/svode"), b"foreign launcher").unwrap()
            }
            _ => unreachable!(),
        }
        assert!(classify_completed(&fixture).is_err(), "{case}");
        assert!(provider.prepare().is_err());
        assert_denied(&fixture);
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }
}

fn historical_ordinary_fixture() -> Bootstrap {
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    select(&fixture, &mut provider);
    finish(&fixture, &mut provider, 'b').unwrap();
    authorize_history(&fixture, &mut provider, 'b').unwrap();
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    fixture
}

fn ordinary_image(
    fixture: &Bootstrap,
    kind: RuntimeKind,
    version: &str,
    launcher: &[u8],
) -> Runtime {
    fs::write(fixture.bin.join(LAUNCHER_BINARY), launcher).unwrap();
    let image = fixture.desktop().immutable_image_sha256().unwrap();
    let record = RuntimeRecord {
        kind,
        version: version.into(),
        binaries: (kind == RuntimeKind::Desktop).then(|| fixture.bin.clone()),
        ssh_bridge: BUNDLE_HAS_SSH_BRIDGE,
        legacy_lineage_sha256: completed_record(fixture).migration_lineage_sha256,
    };
    fixture
        .layout
        .create_runtime(
            &record,
            Some(&image),
            layout::RuntimeDirectoryMode::Owned,
            |dir| {
                crate::image::fill(
                    dir,
                    &fixture.bin,
                    &fixture.payload,
                    &image,
                    layout::RuntimeDirectoryMode::Owned,
                )
            },
        )
        .unwrap()
}

fn write_ordinary_fixture_pending(fixture: &Bootstrap, pending: &Pending) {
    let transaction = fixture.layout.installation_lock().unwrap();
    let idle = fixture.layout.try_idle_installation().unwrap().unwrap();
    fixture
        .layout
        .write_pending_journal_at(&idle, &PendingJournal::Ordinary(pending.clone()))
        .unwrap();
    drop((transaction, idle));
}

fn assert_prepared_ordinary(
    fixture: &Bootstrap,
    current: &Runtime,
    standby: Option<&Runtime>,
    pending: Option<&Pending>,
) {
    let receipt = snapshot(&completed(fixture));
    let pending_file = fixture
        .journal()
        .exists()
        .then(|| snapshot(&fixture.journal()));
    let root = identity(fixture.layout.root());
    {
        let transaction = fixture.layout.installation_lock().unwrap();
        let idle = fixture.layout.try_idle_installation().unwrap().unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &idle)
            .unwrap();
        assert_eq!(
            read.lineage(),
            completed_record(fixture)
                .migration_lineage_sha256
                .as_deref()
                .unwrap()
        );
        assert_eq!(read.current().dir, current.dir);
        assert_eq!(
            read.standalone().map(|runtime| &runtime.dir),
            standby.map(|runtime| &runtime.dir)
        );
        assert_eq!(
            serde_json::to_vec(&read.pending()).unwrap(),
            serde_json::to_vec(&pending).unwrap()
        );
        if let Some(pending) = pending {
            assert!(
                fixture
                    .layout
                    .read_receipt_journal_at(&idle, JournalSlot::Completed)
                    .is_err()
            );
            assert_eq!(
                read.runtime(&pending.candidate).unwrap().dir,
                fixture.layout.runtime_dir(&pending.candidate)
            );
            assert_eq!(
                read.runtime(pending.previous.as_ref().unwrap())
                    .unwrap()
                    .dir,
                fixture
                    .layout
                    .runtime_dir(pending.previous.as_ref().unwrap())
            );
        }
    }
    assert!(matches!(
        classify_completed(fixture).unwrap(),
        JournalClassification::PreparedHistorical(_)
    ));
    assert!(fixture.layout.guard_prehost_ingress().is_err());
    assert!(fixture.layout.guard_ordinary_pending().is_err());
    assert_eq!(snapshot(&completed(fixture)), receipt);
    assert_eq!(
        fixture
            .journal()
            .exists()
            .then(|| snapshot(&fixture.journal())),
        pending_file
    );
    assert_eq!(identity(fixture.layout.root()), root);
}

fn install_fixture_launchers(fixture: &Bootstrap, source: &Runtime) {
    fixture
        .layout
        .install_launchers(&source.binary(LAUNCHER_BINARY), Launchers::Owner)
        .unwrap();
}

#[test]
fn historical_ordinary_read_desktop_pending_exact_native_phases() {
    if !isolated("historical_ordinary_read_desktop_pending_exact_native_phases") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let previous = fixture.layout.active().unwrap();
    let standby = ordinary_image(&fixture, RuntimeKind::Standalone, "0.0.12", b"standby");
    fixture.layout.set_standalone(&standby).unwrap();
    let candidate = ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.13", b"next launcher");
    let mut pending = Pending {
        previous: Some(runtime_id(&previous).unwrap().to_owned()),
        candidate: runtime_id(&candidate).unwrap().to_owned(),
        standalone: Some(runtime_id(&standby).unwrap().to_owned()),
        phase: Phase::Waiting,
        confirmation: None,
        error: None,
        historical_restart_origin: None,
        historical_standby_adjustment: None,
    };
    assert_prepared_ordinary(&fixture, &previous, Some(&standby), None);
    for phase in [
        Phase::Waiting,
        Phase::Retiring,
        Phase::Booting,
        Phase::Failed,
    ] {
        pending.phase = phase;
        pending.error = (phase == Phase::Failed).then(|| "previous launch failed".into());
        write_ordinary_fixture_pending(&fixture, &pending);
        fixture.layout.activate(&previous).unwrap();
        install_fixture_launchers(&fixture, &previous);
        assert_prepared_ordinary(&fixture, &previous, Some(&standby), Some(&pending));

        // Independent stable-leaf replacements are an actual publication
        // boundary, not a third set of launcher bytes.
        fs::copy(
            candidate.binary(LAUNCHER_BINARY),
            fixture.layout.launcher("svode"),
        )
        .unwrap();
        assert_prepared_ordinary(&fixture, &previous, Some(&standby), Some(&pending));
        install_fixture_launchers(&fixture, &candidate);
        fixture.layout.activate(&candidate).unwrap();
        assert_prepared_ordinary(&fixture, &candidate, Some(&standby), Some(&pending));
        if phase != Phase::Waiting {
            // Rollback may have copied back only one launcher before
            // restoring current.
            fs::copy(
                previous.binary(LAUNCHER_BINARY),
                fixture.layout.launcher("svode"),
            )
            .unwrap();
            assert_prepared_ordinary(&fixture, &candidate, Some(&standby), Some(&pending));
        }
    }
    // The actual production routes (including uninstall, server admission
    // and cancellation) still refuse this historical ordinary pending.
    assert_denied(&fixture);
    assert!(
        fixture
            .layout
            .cancel_restart(&pending.candidate, "not authorized")
            .is_err()
    );
}

#[test]
fn historical_ordinary_read_standalone_pending_selector_transition() {
    if !isolated("historical_ordinary_read_standalone_pending_selector_transition") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let original = fixture.layout.active().unwrap();
    let previous = ordinary_image(
        &fixture,
        RuntimeKind::Standalone,
        "0.0.13",
        b"old standalone",
    );
    fixture.layout.set_standalone(&previous).unwrap();
    fixture.layout.activate(&previous).unwrap();
    install_fixture_launchers(&fixture, &previous);
    let candidate = ordinary_image(
        &fixture,
        RuntimeKind::Standalone,
        "0.0.14",
        b"new standalone",
    );
    let foreign = ordinary_image(
        &fixture,
        RuntimeKind::Standalone,
        "0.0.15",
        b"other standalone",
    );
    assert_prepared_ordinary(&fixture, &previous, Some(&previous), None);
    let mut pending = Pending {
        previous: Some(runtime_id(&previous).unwrap().to_owned()),
        candidate: runtime_id(&candidate).unwrap().to_owned(),
        standalone: Some(runtime_id(&previous).unwrap().to_owned()),
        phase: Phase::Waiting,
        confirmation: None,
        error: None,
        historical_restart_origin: None,
        historical_standby_adjustment: None,
    };
    write_ordinary_fixture_pending(&fixture, &pending);
    assert_prepared_ordinary(&fixture, &previous, Some(&previous), Some(&pending));
    install_fixture_launchers(&fixture, &candidate);
    fixture.layout.set_standalone(&candidate).unwrap();
    assert_prepared_ordinary(&fixture, &previous, Some(&candidate), Some(&pending));
    fs::copy(
        previous.binary(LAUNCHER_BINARY),
        fixture.layout.launcher("svode"),
    )
    .unwrap();
    assert!(classify_completed(&fixture).is_err()); // standby switched only after both launchers
    install_fixture_launchers(&fixture, &candidate);
    fixture.layout.activate(&candidate).unwrap();
    assert_prepared_ordinary(&fixture, &candidate, Some(&candidate), Some(&pending));
    fixture.layout.set_standalone(&previous).unwrap();
    assert!(classify_completed(&fixture).is_err()); // Waiting cannot roll back already-switched current
    pending.phase = Phase::Booting;
    write_ordinary_fixture_pending(&fixture, &pending);
    assert!(classify_completed(&fixture).is_err()); // rollback restores launcher pair before standby
    install_fixture_launchers(&fixture, &previous);
    assert_prepared_ordinary(&fixture, &candidate, Some(&previous), Some(&pending));
    fixture.layout.activate(&previous).unwrap();
    assert_prepared_ordinary(&fixture, &previous, Some(&previous), Some(&pending));

    fixture.layout.set_standalone(&foreign).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fixture.layout.set_standalone(&previous).unwrap();
    fixture.layout.activate(&original).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fixture.layout.activate(&previous).unwrap();
    fs::remove_file(fixture.layout.root().join("standalone")).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fixture.layout.set_standalone(&previous).unwrap();
    assert_denied(&fixture);
}

#[test]
fn historical_ordinary_read_exact_pre_record_and_complete_stage() {
    if !isolated("historical_ordinary_read_exact_pre_record_and_complete_stage") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let active = fixture.layout.active().unwrap();
    let complete = ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.13", b"new launcher");
    let complete_id = runtime_id(&complete).unwrap();
    let complete_stage = fixture
        .layout
        .runtime_dir(&format!(".staging-{complete_id}"));
    fs::rename(&complete.dir, &complete_stage).unwrap();
    let incomplete_leaf = ".staging-desktop-0.0.14-abc";
    let incomplete = fixture.layout.runtime_dir(incomplete_leaf);
    fs::create_dir(&incomplete).unwrap();
    fs::set_permissions(&incomplete, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(incomplete.join("bin")).unwrap();
    fs::set_permissions(incomplete.join("bin"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(incomplete.join("bin/svode"), b"partial copied file").unwrap();
    fs::set_permissions(
        incomplete.join("bin/svode"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let before = crate::legacy_retirement::historical_tree_fingerprint(&incomplete).unwrap();
    {
        let transaction = fixture.layout.installation_lock().unwrap();
        let idle = fixture.layout.try_idle_installation().unwrap().unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &idle)
            .unwrap();
        assert_eq!(read.current().dir, active.dir);
        assert!(read.runtime(complete_id).is_none());
        assert!(read.runtime("desktop-0.0.14-abc").is_none());
        assert_eq!(
            read.incomplete_stages(),
            &std::collections::BTreeSet::from([incomplete_leaf.to_owned()])
        );
    }
    assert_eq!(
        crate::legacy_retirement::historical_tree_fingerprint(&incomplete).unwrap(),
        before
    );
    assert_prepared_ordinary(&fixture, &active, None, None);
    let record = incomplete.join(layout::RECORD);
    fs::write(&record, b"bad present record").unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::remove_file(&record).unwrap();
    symlink("nonexistent-runtime-record", &record).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::remove_file(&record).unwrap();
    fs::set_permissions(&incomplete, fs::Permissions::from_mode(0o770)).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::set_permissions(&incomplete, fs::Permissions::from_mode(0o700)).unwrap();
    let runtimes = fixture.layout.root().join(layout::RUNTIMES);
    let original_mode = mode(&runtimes);
    fs::set_permissions(&runtimes, fs::Permissions::from_mode(original_mode | 0o020)).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::set_permissions(&runtimes, fs::Permissions::from_mode(original_mode)).unwrap();
    let orphan = fixture.layout.runtime_dir("desktop-0.0.15-def");
    fs::create_dir(&orphan).unwrap();
    fs::set_permissions(&orphan, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::remove_dir(&orphan).unwrap();
    let unknown = fixture.layout.runtime_dir(".staging-unknown");
    fs::create_dir(&unknown).unwrap();
    fs::set_permissions(&unknown, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::remove_dir(&unknown).unwrap();
    symlink(&incomplete, &unknown).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::remove_file(&unknown).unwrap();
    let valid_named_link = fixture.layout.runtime_dir(".staging-desktop-0.0.16-def");
    symlink(&incomplete, &valid_named_link).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::remove_file(&valid_named_link).unwrap();
    let temporary = fixture.layout.root().join(".pending-install.json.tmp");
    fs::write(&temporary, b"partial").unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::remove_file(&temporary).unwrap();
    let temporary_bin = fixture.layout.root().join("bin/.svode.tmp");
    fs::write(&temporary_bin, b"partial").unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::remove_file(&temporary_bin).unwrap();
    assert_prepared_ordinary(&fixture, &active, None, None);
    let pending = Pending {
        previous: Some(runtime_id(&active).unwrap().to_owned()),
        candidate: complete_id.to_owned(),
        standalone: None,
        phase: Phase::Waiting,
        confirmation: None,
        error: None,
        historical_restart_origin: None,
        historical_standby_adjustment: None,
    };
    write_ordinary_fixture_pending(&fixture, &pending);
    assert!(classify_completed(&fixture).is_err()); // a named staging directory is not a published candidate
    assert_denied(&fixture);
}

#[test]
fn historical_ordinary_read_refuses_unknown_pending_lineage_and_receipt() {
    if !isolated("historical_ordinary_read_refuses_unknown_pending_lineage_and_receipt") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let previous = fixture.layout.active().unwrap();
    let candidate = ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.13", b"next launcher");
    let orphan = ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.14", b"orphan launcher");
    let pending = Pending {
        previous: Some(runtime_id(&previous).unwrap().to_owned()),
        candidate: runtime_id(&candidate).unwrap().to_owned(),
        standalone: None,
        phase: Phase::Waiting,
        confirmation: None,
        error: None,
        historical_restart_origin: None,
        historical_standby_adjustment: None,
    };
    write_ordinary_fixture_pending(&fixture, &pending);
    assert_prepared_ordinary(&fixture, &previous, None, Some(&pending));

    for altered in [
        Pending {
            previous: None,
            ..pending.clone()
        },
        Pending {
            previous: Some(pending.candidate.clone()),
            ..pending.clone()
        },
        Pending {
            candidate: "desktop-0.0.99-def".into(),
            ..pending.clone()
        },
        Pending {
            previous: Some("desktop-0.0.99-def".into()),
            ..pending.clone()
        },
        Pending {
            standalone: Some(runtime_id(&previous).unwrap().into()),
            ..pending.clone()
        },
        Pending {
            standalone: Some("standalone-0.0.99-def".into()),
            ..pending.clone()
        },
        Pending {
            candidate: "../desktop-0.0.13-abc".into(),
            ..pending.clone()
        },
        Pending {
            phase: Phase::Failed,
            ..pending.clone()
        },
        Pending {
            error: Some("unknown error in Waiting".into()),
            ..pending.clone()
        },
    ] {
        write_ordinary_fixture_pending(&fixture, &altered);
        assert!(classify_completed(&fixture).is_err());
    }
    write_ordinary_fixture_pending(&fixture, &pending);
    for runtime in [&candidate, &orphan, &previous] {
        let manifest = runtime.dir.join(layout::RECORD);
        let bytes = fs::read(&manifest).unwrap();
        for lineage in [None, Some("f".repeat(64))] {
            let altered = RuntimeRecord {
                legacy_lineage_sha256: lineage,
                ..runtime.record.clone()
            };
            fs::write(
                &manifest,
                layout::runtime_record_bytes(&altered, runtime.image_sha256.as_deref()).unwrap(),
            )
            .unwrap();
            assert!(classify_completed(&fixture).is_err());
        }
        fs::write(manifest, bytes).unwrap();
    }
    let manifest = previous.dir.join(layout::RECORD);
    let bytes = fs::read(&manifest).unwrap();
    let altered = RuntimeRecord {
        binaries: Some(PathBuf::from("/unbound/original-desktop")),
        ..previous.record.clone()
    };
    fs::write(
        &manifest,
        layout::runtime_record_bytes(&altered, previous.image_sha256.as_deref()).unwrap(),
    )
    .unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::write(manifest, bytes).unwrap();
    let launcher = fixture.layout.launcher("svode");
    fs::write(&launcher, b"part of a known launcher").unwrap();
    assert!(classify_completed(&fixture).is_err());
    install_fixture_launchers(&fixture, &previous);
    let pending_path = fixture.journal();
    let bytes = fs::read(&pending_path).unwrap();
    fs::set_permissions(&pending_path, fs::Permissions::from_mode(0o660)).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::set_permissions(&pending_path, fs::Permissions::from_mode(0o600)).unwrap();
    let mut unknown: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    unknown["phase"] = "unknown".into();
    fs::write(&pending_path, serde_json::to_vec(&unknown).unwrap()).unwrap();
    assert!(classify_completed(&fixture).is_err());
    unknown["phase"] = "waiting".into();
    unknown["extra"] = true.into();
    fs::write(&pending_path, serde_json::to_vec(&unknown).unwrap()).unwrap();
    assert!(classify_completed(&fixture).is_err());
    fs::copy(completed(&fixture), &pending_path).unwrap();
    assert!(classify_completed(&fixture).is_err()); // never Legacy pending + completed
    fs::write(&pending_path, bytes).unwrap();
    assert_prepared_ordinary(&fixture, &previous, None, Some(&pending));

    let receipt = completed(&fixture);
    let retained = fixture
        .layout
        .root()
        .parent()
        .unwrap()
        .join("saved-receipt");
    fs::rename(&receipt, &retained).unwrap();
    assert!(classify_completed(&fixture).is_err());
    assert_denied(&fixture);
    fs::write(&receipt, fs::read(retained).unwrap()).unwrap();
    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(classify_completed(&fixture).is_err()); // copied receipt cannot replace bound inode
}

fn author_historical_desktop(
    fixture: &Bootstrap,
    desktop: &DesktopRuntime<'_>,
) -> Result<Option<Runtime>, InstallError> {
    let transaction = fixture.layout.installation_lock()?;
    let root = File::open(fixture.layout.root()).unwrap();
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)?;
    let prepared = read.author_desktop_candidate(&fixture.layout, desktop)?;
    assert_eq!(
        prepared.observation().lineage(),
        completed_record(fixture)
            .migration_lineage_sha256
            .as_deref()
            .unwrap()
    );
    if let Some(candidate) = prepared.authored() {
        assert_eq!(
            prepared
                .observation()
                .runtime(runtime_id(candidate).unwrap())
                .unwrap()
                .dir,
            candidate.dir
        );
        assert_ne!(prepared.observation().current().dir, candidate.dir);
        assert_eq!(
            candidate.record.legacy_lineage_sha256.as_deref(),
            Some(prepared.observation().lineage())
        );
    }
    Ok(prepared.authored().cloned())
}

fn installation_fingerprint(fixture: &Bootstrap) -> String {
    crate::legacy_retirement::historical_tree_fingerprint(fixture.layout.root()).unwrap()
}

fn runtime_fingerprints(fixture: &Bootstrap) -> std::collections::BTreeMap<PathBuf, String> {
    fs::read_dir(fixture.layout.root().join(layout::RUNTIMES))
        .unwrap()
        .map(|entry| {
            let dir = entry.unwrap().path();
            let fingerprint = crate::legacy_retirement::historical_tree_fingerprint(&dir).unwrap();
            (dir, fingerprint)
        })
        .collect()
}

#[test]
fn historical_desktop_author_creates_only_owned_immutable_candidate_with_live_root() {
    if !isolated("historical_desktop_author_creates_only_owned_immutable_candidate_with_live_root")
    {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let active = fixture.layout.active().unwrap();
    let standby = ordinary_image(&fixture, RuntimeKind::Standalone, "0.0.20", b"standby");
    fixture.layout.set_standalone(&standby).unwrap();
    let pending_candidate = ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.13", b"pending");
    let pending = Pending {
        previous: Some(runtime_id(&active).unwrap().to_owned()),
        candidate: runtime_id(&pending_candidate).unwrap().to_owned(),
        standalone: Some(runtime_id(&standby).unwrap().to_owned()),
        phase: Phase::Waiting,
        confirmation: None,
        error: None,
        historical_restart_origin: None,
        historical_standby_adjustment: None,
    };
    write_ordinary_fixture_pending(&fixture, &pending);
    let receipt = snapshot(&completed(&fixture));
    let pending_file = snapshot(&fixture.journal());
    let root = identity(fixture.layout.root());
    let current = identity(&fixture.layout.root().join(layout::CURRENT));
    let standalone = identity(&fixture.layout.root().join(layout::STANDALONE));
    let retirement = crate::legacy_retirement::historical_tree_fingerprint(
        &fixture.layout.root().join(".legacy-retired"),
    )
    .unwrap();
    let launchers =
        crate::legacy_retirement::historical_tree_fingerprint(&fixture.layout.root().join("bin"))
            .unwrap();
    let prior_runtimes = runtime_fingerprints(&fixture);
    fs::write(
        fixture.bin.join(crate::SERVER_BINARY),
        b"new desktop server",
    )
    .unwrap();
    let desktop = DesktopRuntime {
        version: "0.0.14",
        ..fixture.desktop()
    };
    let image = desktop.immutable_image_sha256().unwrap();
    // Real shared root descriptor held independently of the installation
    // transaction, just as live Work retains its serving lease.
    let live = File::open(fixture.layout.root()).unwrap();
    live.lock_shared().unwrap();
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    let candidate = author_historical_desktop(&fixture, &desktop)
        .unwrap()
        .unwrap();
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    let mut after = runtime_fingerprints(&fixture);
    assert!(after.remove(&candidate.dir).is_some());
    assert_eq!(after, prior_runtimes);
    assert_eq!(candidate.record.version, desktop.version);
    assert_eq!(candidate.record.kind, RuntimeKind::Desktop);
    assert_eq!(candidate.record.binaries.as_deref(), Some(desktop.binaries));
    assert_eq!(candidate.image_sha256.as_deref(), Some(image.as_str()));
    assert_eq!(
        fs::read(candidate.binary(crate::SERVER_BINARY)).unwrap(),
        b"new desktop server"
    );
    assert_eq!(mode(&candidate.dir.join(layout::RECORD)), 0o600);
    assert_eq!(mode(&candidate.dir) & 0o022, 0);
    assert_eq!(mode(&candidate.dir.join("bin")) & 0o022, 0);
    crate::image::verify_unpublished_candidate(&candidate.dir).unwrap();
    candidate.verify_image().unwrap();
    assert_eq!(identity(fixture.layout.root()), root);
    assert_eq!(
        identity(&fixture.layout.root().join(layout::CURRENT)),
        current
    );
    assert_eq!(
        identity(&fixture.layout.root().join(layout::STANDALONE)),
        standalone
    );
    assert_eq!(snapshot(&completed(&fixture)), receipt);
    assert_eq!(snapshot(&fixture.journal()), pending_file);
    assert_eq!(
        crate::legacy_retirement::historical_tree_fingerprint(
            &fixture.layout.root().join(".legacy-retired")
        )
        .unwrap(),
        retirement
    );
    assert_eq!(
        crate::legacy_retirement::historical_tree_fingerprint(&fixture.layout.root().join("bin"))
            .unwrap(),
        launchers
    );
    drop(live);
    assert_prepared_ordinary(&fixture, &active, Some(&standby), Some(&pending));
    let untouched = installation_fingerprint(&fixture);
    assert_denied(&fixture);
    assert!(crate::prepare_immutable_desktop_ownership(&fixture.layout, &desktop).is_err());
    assert_eq!(installation_fingerprint(&fixture), untouched);
}

#[test]
fn historical_desktop_author_unchanged_and_same_version_new_image() {
    if !isolated("historical_desktop_author_unchanged_and_same_version_new_image") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let active = fixture.layout.active().unwrap();
    let before = installation_fingerprint(&fixture);
    assert!(
        author_historical_desktop(&fixture, &fixture.desktop())
            .unwrap()
            .is_none()
    );
    assert_eq!(installation_fingerprint(&fixture), before);

    fs::write(
        fixture.bin.join(crate::SERVER_BINARY),
        b"same release replacement",
    )
    .unwrap();
    let next = author_historical_desktop(&fixture, &fixture.desktop())
        .unwrap()
        .unwrap();
    assert_eq!(next.record.version, active.record.version);
    assert_ne!(next.image_sha256, active.image_sha256);
    assert_ne!(next.dir, active.dir);
    assert_eq!(fixture.layout.active().unwrap().dir, active.dir);
    assert!(!fixture.journal().exists());

    // An identical unselected generation is not automatically adopted.
    let another = author_historical_desktop(&fixture, &fixture.desktop())
        .unwrap()
        .unwrap();
    assert_ne!(another.dir, next.dir);
    assert_eq!(another.image_sha256, next.image_sha256);
    assert_prepared_ordinary(&fixture, &active, None, None);
    assert_denied(&fixture);
}

#[test]
fn historical_desktop_author_ordinary_pending_version_and_phase_rules() {
    if !isolated("historical_desktop_author_ordinary_pending_version_and_phase_rules") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let active = fixture.layout.active().unwrap();
    let original_launcher = fs::read(fixture.bin.join(LAUNCHER_BINARY)).unwrap();
    let newer = ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.15", b"pending newer");
    fs::write(fixture.bin.join(LAUNCHER_BINARY), original_launcher).unwrap();
    let pending = Pending {
        previous: Some(runtime_id(&active).unwrap().to_owned()),
        candidate: runtime_id(&newer).unwrap().to_owned(),
        standalone: None,
        phase: Phase::Waiting,
        confirmation: None,
        error: None,
        historical_restart_origin: None,
        historical_standby_adjustment: None,
    };
    let lower = DesktopRuntime {
        version: "0.0.11",
        ..fixture.desktop()
    };
    let before = installation_fingerprint(&fixture);
    assert_eq!(
        author_historical_desktop(&fixture, &lower)
            .unwrap_err()
            .code,
        "INSTALL_DOWNGRADE"
    );
    assert_eq!(installation_fingerprint(&fixture), before);

    write_ordinary_fixture_pending(&fixture, &pending);
    let before = installation_fingerprint(&fixture);
    // The active same-image request cannot hide an applicable newer Desktop pending.
    assert_eq!(
        author_historical_desktop(&fixture, &fixture.desktop())
            .unwrap_err()
            .code,
        "INSTALL_DOWNGRADE"
    );
    assert_eq!(installation_fingerprint(&fixture), before);
    for phase in [Phase::Retiring, Phase::Booting] {
        write_ordinary_fixture_pending(
            &fixture,
            &Pending {
                phase,
                ..pending.clone()
            },
        );
        let before = installation_fingerprint(&fixture);
        let desktop = DesktopRuntime {
            version: "0.0.16",
            ..fixture.desktop()
        };
        assert_eq!(
            author_historical_desktop(&fixture, &desktop)
                .unwrap_err()
                .code,
            "INSTALL_UPDATE_IN_PROGRESS"
        );
        assert_eq!(installation_fingerprint(&fixture), before);
    }

    let failed = Pending {
        phase: Phase::Failed,
        error: Some("restart failed".into()),
        ..pending
    };
    write_ordinary_fixture_pending(&fixture, &failed);
    let before = installation_fingerprint(&fixture);
    assert!(
        author_historical_desktop(&fixture, &fixture.desktop())
            .unwrap()
            .is_none()
    );
    assert_eq!(installation_fingerprint(&fixture), before);
    let desktop = DesktopRuntime {
        version: "0.0.13",
        ..fixture.desktop()
    };
    let next = author_historical_desktop(&fixture, &desktop)
        .unwrap()
        .unwrap();
    assert_eq!(next.record.version, "0.0.13");
    assert_prepared_ordinary(&fixture, &active, None, Some(&failed));
    assert_denied(&fixture);
}

#[test]
fn historical_desktop_author_rejects_unknown_or_linked_source_before_copy() {
    if !isolated("historical_desktop_author_rejects_unknown_or_linked_source_before_copy") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let before = installation_fingerprint(&fixture);
    let server = fixture.bin.join(crate::SERVER_BINARY);
    let moved = fixture.bin.join("moved-server");
    fs::rename(&server, &moved).unwrap();
    assert!(author_historical_desktop(&fixture, &fixture.desktop()).is_err());
    assert_eq!(installation_fingerprint(&fixture), before);
    symlink(&moved, &server).unwrap();
    assert!(author_historical_desktop(&fixture, &fixture.desktop()).is_err());
    assert_eq!(installation_fingerprint(&fixture), before);
    fs::remove_file(&server).unwrap();
    fs::rename(&moved, &server).unwrap();
    let relative = DesktopRuntime {
        binaries: Path::new("bin"),
        ..fixture.desktop()
    };
    assert!(author_historical_desktop(&fixture, &relative).is_err());
    assert_eq!(installation_fingerprint(&fixture), before);
    assert_denied(&fixture);
}

#[test]
fn historical_desktop_author_refuses_stale_actual_topology_even_if_fresh_read_valid() {
    if !isolated("historical_desktop_author_refuses_stale_actual_topology_even_if_fresh_read_valid")
    {
        return;
    }
    for change in ["current", "standalone", "pending", "unselected"] {
        let fixture = historical_ordinary_fixture();
        let active = fixture.layout.active().unwrap();
        let candidate = ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.13", b"pending");
        let standby = ordinary_image(&fixture, RuntimeKind::Standalone, "0.0.12", b"standby");
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        match change {
            "current" => fixture.layout.activate(&active).unwrap(), // same target, different exact selector
            "standalone" => fixture.layout.set_standalone(&standby).unwrap(),
            "pending" => fixture
                .layout
                .write_pending_journal_at(
                    &root,
                    &PendingJournal::Ordinary(Pending {
                        previous: Some(runtime_id(&active).unwrap().to_owned()),
                        candidate: runtime_id(&candidate).unwrap().to_owned(),
                        standalone: None,
                        phase: Phase::Waiting,
                        confirmation: None,
                        error: None,
                        historical_restart_origin: None,
                        historical_standby_adjustment: None,
                    }),
                )
                .unwrap(),
            "unselected" => {
                ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.14", b"other");
            }
            _ => unreachable!(),
        }
        fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        let before = installation_fingerprint(&fixture);
        let desktop = DesktopRuntime {
            version: "0.0.16",
            ..fixture.desktop()
        };
        assert!(
            read.author_desktop_candidate(&fixture.layout, &desktop)
                .is_err(),
            "{change}"
        );
        assert_eq!(installation_fingerprint(&fixture), before, "{change}");
    }
}

#[test]
fn historical_desktop_author_refuses_changed_source_or_topology_after_real_copy() {
    if !isolated("historical_desktop_author_refuses_changed_source_or_topology_after_real_copy") {
        return;
    }
    for change in ["source", "selector", "extra-generation", "candidate-image"] {
        let fixture = historical_ordinary_fixture();
        let active = fixture.layout.active().unwrap();
        let receipt = snapshot(&completed(&fixture));
        let launchers = crate::legacy_retirement::historical_tree_fingerprint(
            &fixture.layout.root().join("bin"),
        )
        .unwrap();
        let retired = crate::legacy_retirement::historical_tree_fingerprint(
            &fixture.layout.root().join(".legacy-retired"),
        )
        .unwrap();
        let prior = runtime_fingerprints(&fixture);
        let desktop = DesktopRuntime {
            version: "0.0.13",
            ..fixture.desktop()
        };
        let image = desktop.immutable_image_sha256().unwrap();
        let mut copied = None;
        {
            let transaction = fixture.layout.installation_lock().unwrap();
            let root = File::open(fixture.layout.root()).unwrap();
            let read = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &root)
                .unwrap();
            let result = read.author_desktop_candidate_with_interruption(
                &fixture.layout,
                &desktop,
                |candidate| {
                    candidate.verify_image().unwrap();
                    copied = Some(candidate.dir.clone());
                    match change {
                        "source" => fs::write(
                            fixture.bin.join(crate::SERVER_BINARY),
                            b"source changed after copy",
                        )
                        .unwrap(),
                        "selector" => fixture.layout.activate(&active).unwrap(),
                        "extra-generation" => {
                            // A second complete, same-lineage generation is
                            // a valid read shape but not this writer's delta.
                            let launcher = fs::read(fixture.bin.join(LAUNCHER_BINARY)).unwrap();
                            ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.14", &launcher);
                        }
                        "candidate-image" => {
                            fs::write(candidate.binary(crate::SERVER_BINARY), b"copy changed")
                                .unwrap()
                        }
                        _ => unreachable!(),
                    }
                },
            );
            assert!(result.is_err(), "{change}");
        }
        let copied = copied.expect("real candidate created before interruption");
        let runtime = fixture.layout.read_runtime_record(copied.clone()).unwrap();
        assert_eq!(runtime.image_sha256.as_deref(), Some(image.as_str()));
        assert_eq!(fixture.layout.active().unwrap().dir, active.dir);
        assert!(!fixture.journal().exists());
        assert!(!fixture.layout.root().join(layout::STANDALONE).exists());
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(
            crate::legacy_retirement::historical_tree_fingerprint(
                &fixture.layout.root().join("bin")
            )
            .unwrap(),
            launchers
        );
        assert_eq!(
            crate::legacy_retirement::historical_tree_fingerprint(
                &fixture.layout.root().join(".legacy-retired")
            )
            .unwrap(),
            retired
        );
        let after = runtime_fingerprints(&fixture);
        assert!(after.contains_key(&copied)); // unknown failed copy is not GC'd or adopted
        assert_eq!(
            after.len(),
            prior.len() + if change == "extra-generation" { 2 } else { 1 }
        );
        assert!(
            prior
                .iter()
                .all(|(path, fingerprint)| after.get(path) == Some(fingerprint))
        );
        if change == "candidate-image" {
            assert!(runtime.verify_image().is_err());
            assert!(classify_completed(&fixture).is_err());
        } else {
            runtime.verify_image().unwrap();
            assert_prepared_ordinary(&fixture, &active, None, None);
        }
        assert_denied(&fixture);
    }
}

fn pending_fixture(
    fixture: &Bootstrap,
    phase: Phase,
    version: &str,
) -> (Runtime, Runtime, Pending) {
    let previous = fixture.layout.active().unwrap();
    let candidate = ordinary_image(
        fixture,
        RuntimeKind::Desktop,
        version,
        b"prior pending launcher",
    );
    let pending = Pending {
        candidate: runtime_id(&candidate).unwrap().to_owned(),
        previous: Some(runtime_id(&previous).unwrap().to_owned()),
        standalone: fixture
            .layout
            .standalone()
            .as_ref()
            .map(|runtime| runtime_id(runtime).unwrap().to_owned()),
        phase,
        confirmation: None,
        error: (phase == Phase::Failed).then(|| "previous restart failed".into()),
        historical_restart_origin: None,
        historical_standby_adjustment: None,
    };
    write_ordinary_fixture_pending(fixture, &pending);
    (previous, candidate, pending)
}

fn actual_ordinary_pending(fixture: &Bootstrap) -> Pending {
    match PendingJournal::decode(&fs::read(fixture.journal()).unwrap()).unwrap() {
        PendingJournal::Ordinary(pending) => pending,
        PendingJournal::Legacy(_) => panic!("expected ordinary journal shape"),
    }
}

fn stage_historical_waiting(fixture: &Bootstrap, desktop: &DesktopRuntime<'_>) -> Pending {
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    let authored = read
        .author_desktop_candidate(&fixture.layout, desktop)
        .unwrap();
    let candidate = authored.authored().unwrap();
    let expected = waiting_pending(
        candidate,
        Some(authored.observation().current()),
        authored.observation().standalone(),
    )
    .unwrap();
    assert_eq!(expected.candidate, runtime_id(candidate).unwrap());
    assert_eq!(
        expected.previous.as_deref(),
        Some(runtime_id(authored.observation().current()).unwrap())
    );
    assert_eq!(
        expected.standalone.as_deref(),
        authored
            .observation()
            .standalone()
            .map(|runtime| runtime_id(runtime).unwrap())
    );
    assert!(
        expected.phase == Phase::Waiting
            && expected.confirmation.is_none()
            && expected.error.is_none()
    );
    let receipt = snapshot(&completed(fixture));
    let current = identity(&fixture.layout.root().join(layout::CURRENT));
    let standby_path = fixture.layout.root().join(layout::STANDALONE);
    let standby = standby_path.exists().then(|| identity(&standby_path));
    let root_identity = identity(fixture.layout.root());
    let runtimes_identity = identity(&fixture.layout.root().join(layout::RUNTIMES));
    let runtimes = runtime_fingerprints(fixture);
    let launchers =
        crate::legacy_retirement::historical_tree_fingerprint(&fixture.layout.root().join("bin"))
            .unwrap();
    let retired = crate::legacy_retirement::historical_tree_fingerprint(
        &fixture.layout.root().join(".legacy-retired"),
    )
    .unwrap();

    let staged = authored
        .author_waiting_pending(&fixture.layout)
        .unwrap()
        .unwrap();
    assert!(staged.pending() == Some(&expected));
    assert!(actual_ordinary_pending(fixture) == expected);
    assert_eq!(
        fs::read(fixture.journal()).unwrap(),
        serde_json::to_vec(&PendingJournal::Ordinary(expected.clone())).unwrap()
    );
    assert_eq!(mode(&fixture.journal()), 0o600);
    assert_eq!(snapshot(&completed(fixture)), receipt);
    assert_eq!(
        identity(&fixture.layout.root().join(layout::CURRENT)),
        current
    );
    assert_eq!(
        standby_path.exists().then(|| identity(&standby_path)),
        standby
    );
    assert_eq!(
        identity(&fixture.layout.root().join(layout::RUNTIMES)),
        runtimes_identity
    );
    assert_eq!(runtime_fingerprints(fixture), runtimes);
    let after_root = identity(fixture.layout.root());
    assert_eq!(
        (
            after_root.device,
            after_root.inode,
            after_root.uid,
            after_root.gid,
            after_root.mode
        ),
        (
            root_identity.device,
            root_identity.inode,
            root_identity.uid,
            root_identity.gid,
            root_identity.mode
        )
    );
    assert_eq!(
        crate::legacy_retirement::historical_tree_fingerprint(&fixture.layout.root().join("bin"))
            .unwrap(),
        launchers
    );
    assert_eq!(
        crate::legacy_retirement::historical_tree_fingerprint(
            &fixture.layout.root().join(".legacy-retired")
        )
        .unwrap(),
        retired
    );
    assert_ne!(
        staged.current().dir,
        staged.runtime(&expected.candidate).unwrap().dir
    );
    assert!(!fs::read_dir(fixture.layout.root()).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".pending-install.json.")
    }));
    assert!(fixture.layout.guard_ordinary_pending().is_err());
    expected
}

#[test]
fn historical_pending_author_live_new_waiting_and_failed_replacement() {
    if !isolated("historical_pending_author_live_new_waiting_and_failed_replacement") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let active = fixture.layout.active().unwrap();
    let standby = ordinary_image(&fixture, RuntimeKind::Standalone, "0.0.20", b"standby");
    fixture.layout.set_standalone(&standby).unwrap();
    let receipt = snapshot(&completed(&fixture));
    let live = File::open(fixture.layout.root()).unwrap();
    live.lock_shared().unwrap();
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());

    let first = stage_historical_waiting(
        &fixture,
        &DesktopRuntime {
            version: "0.0.13",
            ..fixture.desktop()
        },
    );
    {
        // A known Waiting confirmation belongs only to its exact old
        // candidate; the same ordinary new Pending starts without it.
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        fixture
            .layout
            .write_pending_journal_at(
                &root,
                &PendingJournal::Ordinary(Pending {
                    confirmation: Some("old confirmation".into()),
                    ..first.clone()
                }),
            )
            .unwrap();
        drop(transaction);
    }
    let first_slot = identity(&fixture.journal());
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    fs::write(
        fixture.bin.join(crate::SERVER_BINARY),
        b"new immutable desktop",
    )
    .unwrap();
    let second = stage_historical_waiting(
        &fixture,
        &DesktopRuntime {
            version: "0.0.14",
            ..fixture.desktop()
        },
    );
    assert_ne!(first.candidate, second.candidate);
    assert_ne!(identity(&fixture.journal()).inode, first_slot.inode);
    assert!(fixture.layout.runtime_dir(&first.candidate).is_dir());
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    drop(live);

    // Failed is replaceable only after the exact prior current/standby and
    // current launchers have been restored. Its version no longer blocks.
    let failed = Pending {
        phase: Phase::Failed,
        error: Some("restart failed".into()),
        ..second.clone()
    };
    write_ordinary_fixture_pending(&fixture, &failed);
    let third = stage_historical_waiting(
        &fixture,
        &DesktopRuntime {
            version: "0.0.13",
            ..fixture.desktop()
        },
    );
    assert_ne!(third.candidate, first.candidate);
    assert!(fixture.layout.runtime_dir(&second.candidate).is_dir());
    assert_prepared_ordinary(&fixture, &active, Some(&standby), Some(&third));
    assert_eq!(snapshot(&completed(&fixture)), receipt);
    assert_denied(&fixture);
}

#[test]
fn historical_pending_author_unchanged_and_incomplete_recovery_no_write() {
    if !isolated("historical_pending_author_unchanged_and_incomplete_recovery_no_write") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    {
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        let before = installation_fingerprint(&fixture);
        let authored = read
            .author_desktop_candidate(&fixture.layout, &fixture.desktop())
            .unwrap();
        assert!(authored.authored().is_none());
        assert!(
            authored
                .author_waiting_pending(&fixture.layout)
                .unwrap()
                .is_none()
        );
        assert_eq!(installation_fingerprint(&fixture), before);
        assert!(!fixture.journal().exists());
    }
    let launcher = fs::read(fixture.bin.join(LAUNCHER_BINARY)).unwrap();
    pending_fixture(&fixture, Phase::Failed, "0.0.15");
    fs::write(fixture.bin.join(LAUNCHER_BINARY), launcher).unwrap();
    {
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        let before = installation_fingerprint(&fixture);
        let authored = read
            .author_desktop_candidate(&fixture.layout, &fixture.desktop())
            .unwrap();
        assert!(authored.authored().is_none());
        assert!(
            authored
                .author_waiting_pending(&fixture.layout)
                .unwrap()
                .is_none()
        );
        assert_eq!(installation_fingerprint(&fixture), before);
    }
    let prior = snapshot(&fixture.journal());
    let incomplete = fixture.layout.runtime_dir(".staging-desktop-0.0.14-abc");
    fs::create_dir(&incomplete).unwrap();
    fs::set_permissions(&incomplete, fs::Permissions::from_mode(0o700)).unwrap();
    {
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        assert!(!read.incomplete_stages().is_empty());
        let authored = read
            .author_desktop_candidate(
                &fixture.layout,
                &DesktopRuntime {
                    version: "0.0.13",
                    ..fixture.desktop()
                },
            )
            .unwrap();
        assert!(authored.authored().is_some());
        let before = installation_fingerprint(&fixture);
        assert!(authored.author_waiting_pending(&fixture.layout).is_err());
        assert_eq!(installation_fingerprint(&fixture), before);
        assert_eq!(snapshot(&fixture.journal()), prior);
    }
    assert!(incomplete.is_dir());
    assert_denied(&fixture);
}

#[test]
fn historical_pending_author_refuses_known_mixed_or_selected_prior_transition() {
    if !isolated("historical_pending_author_refuses_known_mixed_or_selected_prior_transition") {
        return;
    }
    for change in [
        "waiting-mixed",
        "waiting-selected",
        "failed-mixed",
        "failed-selected",
        "standby-swapped",
    ] {
        let fixture = historical_ordinary_fixture();
        if change == "standby-swapped" {
            let previous =
                ordinary_image(&fixture, RuntimeKind::Standalone, "0.0.13", b"old standby");
            fixture.layout.activate(&previous).unwrap();
            fixture.layout.set_standalone(&previous).unwrap();
            install_fixture_launchers(&fixture, &previous);
            let candidate =
                ordinary_image(&fixture, RuntimeKind::Standalone, "0.0.14", b"new standby");
            write_ordinary_fixture_pending(
                &fixture,
                &waiting_pending(&candidate, Some(&previous), Some(&previous)).unwrap(),
            );
            install_fixture_launchers(&fixture, &candidate);
            fixture.layout.set_standalone(&candidate).unwrap();
        } else {
            let phase = if change.starts_with("waiting") {
                Phase::Waiting
            } else {
                Phase::Failed
            };
            let (_, candidate, _) = pending_fixture(&fixture, phase, "0.0.13");
            if change.ends_with("mixed") {
                fs::copy(
                    candidate.binary(LAUNCHER_BINARY),
                    fixture.layout.launcher("svode"),
                )
                .unwrap();
            } else {
                install_fixture_launchers(&fixture, &candidate);
                fixture.layout.activate(&candidate).unwrap();
            }
        }
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        let authored = read
            .author_desktop_candidate(
                &fixture.layout,
                &DesktopRuntime {
                    version: "0.0.15",
                    ..fixture.desktop()
                },
            )
            .unwrap();
        assert!(authored.authored().is_some());
        let before = installation_fingerprint(&fixture);
        assert!(
            authored.author_waiting_pending(&fixture.layout).is_err(),
            "{change}"
        );
        assert_eq!(installation_fingerprint(&fixture), before, "{change}");
    }
}

#[test]
fn historical_pending_author_refuses_stale_cut_source_or_candidate_before_write() {
    if !isolated("historical_pending_author_refuses_stale_cut_source_or_candidate_before_write") {
        return;
    }
    for change in [
        "source",
        "image",
        "current",
        "retiring",
        "booting",
        "unknown-temp",
    ] {
        let fixture = historical_ordinary_fixture();
        let (active, _, pending) = pending_fixture(&fixture, Phase::Waiting, "0.0.13");
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        let authored = read
            .author_desktop_candidate(
                &fixture.layout,
                &DesktopRuntime {
                    version: "0.0.14",
                    ..fixture.desktop()
                },
            )
            .unwrap();
        match change {
            "source" => {
                fs::write(fixture.bin.join(crate::SERVER_BINARY), b"source changed").unwrap()
            }
            "image" => fs::write(
                authored.authored().unwrap().binary(crate::SERVER_BINARY),
                b"candidate changed",
            )
            .unwrap(),
            "current" => fixture.layout.activate(&active).unwrap(),
            "retiring" | "booting" => fixture
                .layout
                .write_pending_journal_at(
                    &root,
                    &PendingJournal::Ordinary(Pending {
                        phase: if change == "retiring" {
                            Phase::Retiring
                        } else {
                            Phase::Booting
                        },
                        ..pending
                    }),
                )
                .unwrap(),
            "unknown-temp" => {
                let temp = fixture.layout.root().join(".pending-install.json.unknown");
                fs::write(&temp, b"unknown partial journal").unwrap();
                fs::set_permissions(&temp, fs::Permissions::from_mode(0o600)).unwrap();
            }
            _ => unreachable!(),
        }
        let before = installation_fingerprint(&fixture);
        assert!(
            authored.author_waiting_pending(&fixture.layout).is_err(),
            "{change}"
        );
        assert_eq!(installation_fingerprint(&fixture), before, "{change}");
    }
}

#[test]
fn historical_pending_author_refuses_torn_or_changed_state_at_actual_pre_rename() {
    if !isolated("historical_pending_author_refuses_torn_or_changed_state_at_actual_pre_rename") {
        return;
    }
    for change in [
        "new-torn-slot",
        "replacement-slot",
        "substituted-temp",
        "torn-temp",
        "mixed-launchers",
        "source",
    ] {
        let fixture = historical_ordinary_fixture();
        let prior = if change == "new-torn-slot" {
            None
        } else {
            Some(pending_fixture(&fixture, Phase::Waiting, "0.0.13"))
        };
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        let authored = read
            .author_desktop_candidate(
                &fixture.layout,
                &DesktopRuntime {
                    version: "0.0.14",
                    ..fixture.desktop()
                },
            )
            .unwrap();
        let receipt = snapshot(&completed(&fixture));
        let mut observed_slot = None;
        let mut unknown_temp = None;
        let result = authored.author_waiting_pending_with_interruption(
            &fixture.layout,
            |temp| {
                assert!(temp.is_file());
                assert!(fixture.layout.guard_ordinary_pending().is_err());
                match change {
                    "new-torn-slot" => {
                        fs::write(fixture.journal(), b"{torn").unwrap();
                        fs::set_permissions(fixture.journal(), fs::Permissions::from_mode(0o600))
                            .unwrap();
                    }
                    "replacement-slot" => {
                        let pending = &prior.as_ref().unwrap().2;
                        fixture
                            .layout
                            .write_pending_journal_at(
                                &root,
                                &PendingJournal::Ordinary(Pending {
                                    confirmation: Some("other".into()),
                                    ..pending.clone()
                                }),
                            )
                            .unwrap();
                    }
                    "substituted-temp" => {
                        fs::remove_file(temp).unwrap();
                        fs::write(temp, b"unknown replacement leaf").unwrap();
                        fs::set_permissions(temp, fs::Permissions::from_mode(0o600)).unwrap();
                        unknown_temp = Some((temp.to_path_buf(), snapshot(temp)));
                    }
                    "torn-temp" => {
                        fs::write(temp, b"torn same inode").unwrap();
                        unknown_temp = Some((temp.to_path_buf(), snapshot(temp)));
                    }
                    "mixed-launchers" => {
                        let candidate = &prior.as_ref().unwrap().1;
                        fs::copy(
                            candidate.binary(LAUNCHER_BINARY),
                            fixture.layout.launcher("svode"),
                        )
                        .unwrap();
                    }
                    "source" => fs::write(
                        fixture.bin.join(crate::SERVER_BINARY),
                        b"source changed after sync",
                    )
                    .unwrap(),
                    _ => unreachable!(),
                }
                observed_slot = Some(snapshot(&fixture.journal()));
            },
            || panic!("must not commit an uncertain journal"),
        );
        assert!(result.is_err(), "{change}");
        assert_eq!(
            snapshot(&fixture.journal()),
            observed_slot.expect("actual pre-rename hook")
        );
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        if let Some((temp, expected)) = unknown_temp {
            assert_eq!(snapshot(&temp), expected); // Never unlink a substituted writer leaf.
        }
    }
}

#[test]
fn historical_pending_author_lost_readback_retains_actual_durable_waiting() {
    if !isolated("historical_pending_author_lost_readback_retains_actual_durable_waiting") {
        return;
    }
    for change in ["source", "current", "slot-identity"] {
        let fixture = historical_ordinary_fixture();
        let active = fixture.layout.active().unwrap();
        let receipt = snapshot(&completed(&fixture));
        let mut expected_pending = None;
        {
            let transaction = fixture.layout.installation_lock().unwrap();
            let root = File::open(fixture.layout.root()).unwrap();
            let read = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &root)
                .unwrap();
            let authored = read
                .author_desktop_candidate(
                    &fixture.layout,
                    &DesktopRuntime {
                        version: "0.0.13",
                        ..fixture.desktop()
                    },
                )
                .unwrap();
            let expected =
                waiting_pending(authored.authored().unwrap(), Some(&active), None).unwrap();
            let result = authored.author_waiting_pending_with_interruption(
                &fixture.layout,
                |_| (),
                || {
                    assert!(actual_ordinary_pending(&fixture) == expected);
                    match change {
                        "source" => fs::write(
                            fixture.bin.join(crate::SERVER_BINARY),
                            b"changed after rename",
                        )
                        .unwrap(),
                        "current" => fixture.layout.activate(&active).unwrap(),
                        "slot-identity" => fixture
                            .layout
                            .write_pending_journal_at(
                                &root,
                                &PendingJournal::Ordinary(expected.clone()),
                            )
                            .unwrap(),
                        _ => unreachable!(),
                    }
                    expected_pending = Some(snapshot(&fixture.journal()));
                },
            );
            assert!(result.is_err(), "{change}");
        }
        assert_eq!(
            snapshot(&fixture.journal()),
            expected_pending.expect("durable actual rename"),
            "{change}"
        );
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        let pending = actual_ordinary_pending(&fixture);
        assert_prepared_ordinary(&fixture, &active, None, Some(&pending));
        assert_denied(&fixture);
    }
}

fn desktop_publication_source(fixture: &Bootstrap, probe_succeeds: bool) -> PathBuf {
    let log = fixture
        .bin
        .parent()
        .unwrap()
        .join("historical-version-probe");
    // Actual ordinary --version checker, never starts a serving fixture.
    // The probe log is outside the installation parent and immutable image.
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] || exit 91\nprintf x >> '{}'\nexit {}\n",
        log.display(),
        if probe_succeeds { 0 } else { 1 },
    );
    svode_testkit::write_executable(fixture.bin.join(crate::SERVER_BINARY), script).unwrap();
    fs::write(fixture.bin.join(LAUNCHER_BINARY), b"later Desktop launcher").unwrap();
    log
}

fn publish_historical_waiting(fixture: &Bootstrap) -> Result<bool, InstallError> {
    let transaction = fixture.layout.installation_lock()?;
    let root = File::open(fixture.layout.root()).unwrap();
    fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)?
        .recover_idle(&fixture.layout)
}

fn publish_historical_interrupted(
    fixture: &Bootstrap,
    interrupt: impl FnMut(
        crate::update::legacy_completion::PublicationCheckpoint,
        &Path,
    ) -> Result<(), InstallError>,
) -> Result<bool, InstallError> {
    let transaction = fixture.layout.installation_lock()?;
    let root = File::open(fixture.layout.root()).unwrap();
    fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)?
        .recover_idle_with_interruption(&fixture.layout, interrupt)
}

fn publication_pending(fixture: &Bootstrap) -> (Pending, PathBuf) {
    let probe = desktop_publication_source(fixture, true);
    let pending = stage_historical_waiting(
        fixture,
        &DesktopRuntime {
            version: "0.0.13",
            ..fixture.desktop()
        },
    );
    (pending, probe)
}

fn assert_historical_published(fixture: &Bootstrap, pending: &Pending) {
    let current = fixture.layout.active().unwrap();
    assert_eq!(runtime_id(&current).unwrap(), pending.candidate);
    assert!(current.verify_image().is_ok());
    for name in crate::LAUNCHERS {
        assert_eq!(
            fs::read(fixture.layout.launcher(name)).unwrap(),
            fs::read(current.binary(LAUNCHER_BINARY)).unwrap()
        );
    }
    assert!(!fixture.journal().exists());
    assert_eq!(
        fixture
            .layout
            .standalone()
            .as_ref()
            .map(|standby| runtime_id(standby).unwrap().to_owned()),
        pending.standalone
    );
    assert_prepared_ordinary(
        fixture,
        &current,
        fixture.layout.standalone().as_ref(),
        None,
    );
    assert_denied(fixture);
}

#[test]
fn historical_waiting_publish_busy_then_actual_native_complete() {
    if !isolated("historical_waiting_publish_busy_then_actual_native_complete") {
        return;
    }
    for busy in [true, false] {
        let fixture = historical_ordinary_fixture();
        let standby = ordinary_image(&fixture, RuntimeKind::Standalone, "0.0.20", b"standby");
        fixture.layout.set_standalone(&standby).unwrap();
        if !busy {
            // A historical Desktop candidate may replace a selected
            // immutable standalone while retaining that exact standby.
            fixture.layout.activate(&standby).unwrap();
            install_fixture_launchers(&fixture, &standby);
        }
        let probe = desktop_publication_source(&fixture, true);
        let live = busy.then(|| {
            let file = File::open(fixture.layout.root()).unwrap();
            file.lock_shared().unwrap();
            file
        });
        let receipt = snapshot(&completed(&fixture));
        let retirement = crate::legacy_retirement::historical_tree_fingerprint(
            &fixture.layout.root().join(".legacy-retired"),
        )
        .unwrap();
        let standby = identity(&fixture.layout.root().join(layout::STANDALONE));
        let pending;
        let all_runtimes;
        {
            let transaction = fixture.layout.installation_lock().unwrap();
            let root = File::open(fixture.layout.root()).unwrap();
            let read = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &root)
                .unwrap();
            let authored = read
                .author_desktop_candidate(
                    &fixture.layout,
                    &DesktopRuntime {
                        version: "0.0.13",
                        ..fixture.desktop()
                    },
                )
                .unwrap();
            let waiting = authored
                .author_waiting_pending(&fixture.layout)
                .unwrap()
                .unwrap();
            pending = waiting.pending().unwrap().clone();
            all_runtimes = runtime_fingerprints(&fixture);
            let before = installation_fingerprint(&fixture);
            assert_eq!(waiting.recover_idle(&fixture.layout).unwrap(), !busy);
            if busy {
                assert_eq!(installation_fingerprint(&fixture), before);
                assert!(!probe.exists());
                assert!(fixture.layout.try_idle_installation().unwrap().is_none());
            }
        }
        drop(live);
        if busy {
            assert!(publish_historical_waiting(&fixture).unwrap());
        }
        assert_eq!(fs::read(&probe).unwrap(), b"x");
        assert_historical_published(&fixture, &pending);
        let already_complete = installation_fingerprint(&fixture);
        assert!(!publish_historical_waiting(&fixture).unwrap());
        assert_eq!(installation_fingerprint(&fixture), already_complete);
        assert_eq!(fs::read(&probe).unwrap(), b"x");
        assert_eq!(runtime_fingerprints(&fixture), all_runtimes);
        assert_eq!(
            identity(&fixture.layout.root().join(layout::STANDALONE)),
            standby
        );
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(
            crate::legacy_retirement::historical_tree_fingerprint(
                &fixture.layout.root().join(".legacy-retired")
            )
            .unwrap(),
            retirement
        );
    }
}

#[test]
fn historical_waiting_publish_recovers_each_actual_durable_partial_without_rewriting() {
    use crate::update::legacy_completion::PublicationCheckpoint as At;
    if !isolated(
        "historical_waiting_publish_recovers_each_actual_durable_partial_without_rewriting",
    ) {
        return;
    }
    for stop in ["svode", "svode-mcp", "current"] {
        let fixture = historical_ordinary_fixture();
        let active = fixture.layout.active().unwrap();
        let (pending, probe) = publication_pending(&fixture);
        let receipt = snapshot(&completed(&fixture));
        let pending_file = snapshot(&fixture.journal());
        let all_runtimes = runtime_fingerprints(&fixture);
        let stopped = if stop == "current" {
            fixture.layout.root().join(layout::CURRENT)
        } else {
            fixture.layout.launcher(stop)
        };
        assert!(
            publish_historical_interrupted(&fixture, |at, path| {
                if at == At::AfterRename && path == stopped {
                    return Err(interrupted());
                }
                Ok(())
            })
            .is_err(),
            "{stop}"
        );
        assert_eq!(snapshot(&fixture.journal()), pending_file);
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(fs::read(&probe).unwrap(), b"x");
        let first = snapshot(&fixture.layout.launcher("svode"));
        let second = (stop != "svode").then(|| snapshot(&fixture.layout.launcher("svode-mcp")));
        let selected = identity(&fixture.layout.root().join(layout::CURRENT));
        if stop == "current" {
            assert_eq!(
                runtime_id(&fixture.layout.active().unwrap()).unwrap(),
                pending.candidate
            );
        } else {
            assert_eq!(fixture.layout.active().unwrap().dir, active.dir);
        }
        assert!(publish_historical_waiting(&fixture).unwrap(), "{stop}");
        assert_historical_published(&fixture, &pending);
        assert_eq!(snapshot(&fixture.layout.launcher("svode")), first);
        if let Some(second) = second {
            assert_eq!(snapshot(&fixture.layout.launcher("svode-mcp")), second);
        }
        if stop == "current" {
            assert_eq!(
                identity(&fixture.layout.root().join(layout::CURRENT)),
                selected
            );
            assert_eq!(fs::read(&probe).unwrap(), b"x"); // no second version probe
        } else {
            assert_eq!(fs::read(&probe).unwrap(), b"xx");
        }
        assert_eq!(runtime_fingerprints(&fixture), all_runtimes);
        assert_eq!(snapshot(&completed(&fixture)), receipt);
    }
}

#[test]
fn historical_waiting_publish_refuses_stale_read_and_records_known_probe_failure() {
    if !isolated("historical_waiting_publish_refuses_stale_read_and_records_known_probe_failure") {
        return;
    }
    for change in ["pending", "candidate", "current", "probe"] {
        let fixture = historical_ordinary_fixture();
        let active = fixture.layout.active().unwrap();
        let probe = desktop_publication_source(&fixture, change != "probe");
        let pending = stage_historical_waiting(
            &fixture,
            &DesktopRuntime {
                version: "0.0.13",
                ..fixture.desktop()
            },
        );
        let receipt = snapshot(&completed(&fixture));
        let launchers = crate::legacy_retirement::historical_tree_fingerprint(
            &fixture.layout.root().join("bin"),
        )
        .unwrap();
        {
            let transaction = fixture.layout.installation_lock().unwrap();
            let root = File::open(fixture.layout.root()).unwrap();
            let read = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &root)
                .unwrap();
            match change {
                "pending" => fixture
                    .layout
                    .write_pending_journal_at(&root, &PendingJournal::Ordinary(pending.clone()))
                    .unwrap(),
                "candidate" => fs::write(
                    fixture
                        .layout
                        .runtime_dir(&pending.candidate)
                        .join("bin")
                        .join(crate::SERVER_BINARY),
                    b"tampered candidate",
                )
                .unwrap(),
                "current" => fixture.layout.activate(&active).unwrap(),
                _ => {}
            }
            let before = installation_fingerprint(&fixture);
            let current = identity(&fixture.layout.root().join(layout::CURRENT));
            let result = read.recover_idle(&fixture.layout);
            assert!(result.is_err(), "{change}");
            if change == "probe" {
                let error = result.unwrap_err();
                assert_eq!(error.code, "INSTALL_RUNTIME_START_FAILED");
                let mut expected = pending.clone();
                expected.fail(&error);
                assert!(actual_ordinary_pending(&fixture) == expected);
                assert_eq!(
                    identity(&fixture.layout.root().join(layout::CURRENT)),
                    current
                );
                assert_eq!(
                    crate::legacy_retirement::historical_tree_fingerprint(
                        &fixture.layout.root().join("bin")
                    )
                    .unwrap(),
                    launchers
                );
            } else {
                assert_eq!(installation_fingerprint(&fixture), before, "{change}");
            }
        }
        if change == "probe" {
            assert_eq!(fs::read(probe).unwrap(), b"x");
        } else {
            assert!(!probe.exists());
        }
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_denied(&fixture);
    }
}

#[test]
fn historical_waiting_publish_refuses_torn_or_unknown_actual_staged_leaves() {
    use crate::update::legacy_completion::PublicationCheckpoint as At;
    if !isolated("historical_waiting_publish_refuses_torn_or_unknown_actual_staged_leaves") {
        return;
    }
    for change in [
        "before-stage",
        "first-torn",
        "second-replaced",
        "selector-replaced",
        "extra-root",
        "pending-replaced",
    ] {
        let fixture = historical_ordinary_fixture();
        let active = fixture.layout.active().unwrap();
        let (pending, _) = publication_pending(&fixture);
        let receipt = snapshot(&completed(&fixture));
        let current = identity(&fixture.layout.root().join(layout::CURRENT));
        let mut unknown_temp = None;
        let mut slot = None;
        let mut interrupted_at_leaf = false;
        assert!(
            publish_historical_interrupted(&fixture, |at, path| {
                if change == "before-stage"
                    && at == At::BeforeStage
                    && path == fixture.layout.launcher("svode")
                {
                    let directory = File::open(fixture.layout.root()).unwrap();
                    fixture
                        .layout
                        .write_pending_journal_at(
                            &directory,
                            &PendingJournal::Ordinary(pending.clone()),
                        )
                        .unwrap();
                    interrupted_at_leaf = true;
                    slot = Some(snapshot(&fixture.journal()));
                    return Ok(());
                }
                if at != At::BeforeRename {
                    return Ok(());
                }
                let temp = path.file_name().unwrap().to_string_lossy();
                let selected = match change {
                    "first-torn" | "extra-root" | "pending-replaced" => temp.starts_with(".svode."),
                    "second-replaced" => temp.starts_with(".svode-mcp."),
                    "selector-replaced" => temp.starts_with(".current."),
                    _ => unreachable!(),
                };
                if !selected {
                    return Ok(());
                }
                interrupted_at_leaf = true;
                assert!(fixture.layout.guard_ordinary_pending().is_err());
                match change {
                    "first-torn" => {
                        fs::write(path, b"torn same inode").unwrap();
                        unknown_temp = Some((path.to_owned(), identity(path)));
                    }
                    "second-replaced" => {
                        fs::remove_file(path).unwrap();
                        fs::write(path, b"unknown substituted launcher").unwrap();
                        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
                        unknown_temp = Some((path.to_owned(), identity(path)));
                    }
                    "selector-replaced" => {
                        let target = fs::read_link(path).unwrap();
                        fs::remove_file(path).unwrap();
                        symlink(target, path).unwrap(); // even same target is a different inode
                        unknown_temp = Some((path.to_owned(), identity(path)));
                    }
                    "extra-root" => {
                        let unknown = fixture.layout.root().join(".unknown-publication");
                        fs::write(&unknown, b"foreign").unwrap();
                        fs::set_permissions(&unknown, fs::Permissions::from_mode(0o600)).unwrap();
                    }
                    "pending-replaced" => {
                        let directory = File::open(fixture.layout.root()).unwrap();
                        fixture
                            .layout
                            .write_pending_journal_at(
                                &directory,
                                &PendingJournal::Ordinary(pending.clone()),
                            )
                            .unwrap();
                    }
                    _ => unreachable!(),
                }
                slot = Some(snapshot(&fixture.journal()));
                Ok(())
            })
            .is_err(),
            "{change}"
        );
        assert!(interrupted_at_leaf);
        assert_eq!(snapshot(&fixture.journal()), slot.unwrap());
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(
            identity(&fixture.layout.root().join(layout::CURRENT)),
            current
        );
        assert_eq!(fixture.layout.active().unwrap().dir, active.dir);
        if change == "before-stage" {
            let bin = fixture.layout.root().join("bin");
            assert!(!fs::read_dir(bin).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with('.')
            }));
        }
        if let Some((path, exact)) = unknown_temp {
            assert_eq!(identity(&path), exact); // unknown writer evidence not cleaned up
        }
        assert_denied(&fixture);
    }
}

#[test]
fn historical_waiting_publish_posteffect_changes_keep_protection_and_stop() {
    use crate::update::legacy_completion::PublicationCheckpoint as At;
    if !isolated("historical_waiting_publish_posteffect_changes_keep_protection_and_stop") {
        return;
    }
    for change in ["svode", "svode-mcp", "current"] {
        let fixture = historical_ordinary_fixture();
        let active = fixture.layout.active().unwrap();
        let (pending, _) = publication_pending(&fixture);
        let receipt = snapshot(&completed(&fixture));
        let slot = snapshot(&fixture.journal());
        let target = if change == "current" {
            fixture.layout.root().join(layout::CURRENT)
        } else {
            fixture.layout.launcher(change)
        };
        let mut altered = false;
        assert!(
            publish_historical_interrupted(&fixture, |at, path| {
                if at == At::AfterRename && path == target {
                    altered = true;
                    // Same known content/selection but no longer that actual
                    // native writer's exact installed leaf identity.
                    if change == "current" {
                        let current = fixture.layout.active().unwrap();
                        fixture.layout.activate(&current).unwrap();
                    } else {
                        let bytes = fs::read(path).unwrap();
                        fs::write(path, bytes).unwrap();
                    }
                }
                Ok(())
            })
            .is_err(),
            "{change}"
        );
        assert!(altered);
        assert_eq!(snapshot(&fixture.journal()), slot);
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        if change == "current" {
            assert_eq!(
                runtime_id(&fixture.layout.active().unwrap()).unwrap(),
                pending.candidate
            );
        } else {
            assert_eq!(fixture.layout.active().unwrap().dir, active.dir);
        }
        assert_denied(&fixture);
    }
}

#[test]
fn historical_waiting_publish_exact_pending_removal_and_unknown_readback() {
    use crate::update::legacy_completion::PublicationCheckpoint as At;
    if !isolated("historical_waiting_publish_exact_pending_removal_and_unknown_readback") {
        return;
    }
    for before in [true, false] {
        let fixture = historical_ordinary_fixture();
        let (pending, _) = publication_pending(&fixture);
        let receipt = snapshot(&completed(&fixture));
        let all_runtimes = runtime_fingerprints(&fixture);
        let mut changed = false;
        assert!(
            publish_historical_interrupted(&fixture, |at, _| {
                if before && at == At::BeforeRemovePending {
                    let directory = File::open(fixture.layout.root()).unwrap();
                    fixture
                        .layout
                        .write_pending_journal_at(
                            &directory,
                            &PendingJournal::Ordinary(pending.clone()),
                        )
                        .unwrap();
                    changed = true;
                } else if !before && at == At::AfterRemovePending {
                    assert!(!fixture.journal().exists());
                    let current = fixture.layout.active().unwrap();
                    fixture.layout.activate(&current).unwrap();
                    changed = true;
                }
                Ok(())
            })
            .is_err()
        );
        assert!(changed);
        assert_eq!(fixture.journal().exists(), before);
        if before {
            assert!(actual_ordinary_pending(&fixture) == pending);
        }
        assert_eq!(
            runtime_id(&fixture.layout.active().unwrap()).unwrap(),
            pending.candidate
        );
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(runtime_fingerprints(&fixture), all_runtimes);
        assert_denied(&fixture);
    }
}

fn historical_standalone_pending(
    fixture: &Bootstrap,
    phase: Phase,
    probe_succeeds: bool,
) -> (Runtime, Runtime, Pending, PathBuf) {
    let previous = ordinary_image(
        fixture,
        RuntimeKind::Standalone,
        "0.0.13",
        b"prior standalone launcher",
    );
    fixture.layout.activate(&previous).unwrap();
    fixture.layout.set_standalone(&previous).unwrap();
    install_fixture_launchers(fixture, &previous);
    let probe = desktop_publication_source(fixture, probe_succeeds);
    let candidate = ordinary_image(
        fixture,
        RuntimeKind::Standalone,
        "0.0.14",
        b"next standalone launcher",
    );
    let mut pending = waiting_pending(&candidate, Some(&previous), Some(&previous)).unwrap();
    pending.phase = phase;
    if phase == Phase::Failed {
        pending.fail(&InstallError::new(
            "EXISTING_FAILURE",
            "original retained failure",
        ));
    }
    write_ordinary_fixture_pending(fixture, &pending);
    (previous, candidate, pending, probe)
}

fn historical_desktop_pending_phase(
    fixture: &Bootstrap,
    phase: Phase,
) -> (Runtime, Runtime, Pending, PathBuf) {
    let previous = fixture.layout.active().unwrap();
    let (mut pending, probe) = publication_pending(fixture);
    let candidate = fixture
        .layout
        .read_runtime(fixture.layout.runtime_dir(&pending.candidate))
        .unwrap();
    pending.phase = phase;
    if phase == Phase::Failed {
        pending.fail(&InstallError::new(
            "EXISTING_FAILURE",
            "original retained failure",
        ));
    } else if phase == Phase::Retiring || phase == Phase::Booting {
        pending.confirmation = Some("original confirmation".into());
    }
    write_ordinary_fixture_pending(fixture, &pending);
    (previous, candidate, pending, probe)
}

fn select_pending_candidate(fixture: &Bootstrap, candidate: &Runtime) {
    install_fixture_launchers(fixture, candidate);
    if candidate.record.kind == RuntimeKind::Standalone {
        fixture.layout.set_standalone(candidate).unwrap();
    }
    fixture.layout.activate(candidate).unwrap();
}

fn assert_restored_pending(fixture: &Bootstrap, previous: &Runtime, pending: &Pending) {
    assert_eq!(fixture.layout.active().unwrap().dir, previous.dir);
    assert_eq!(
        fixture
            .layout
            .standalone()
            .as_ref()
            .map(|runtime| runtime_id(runtime).unwrap().to_owned()),
        pending.standalone,
    );
    for name in crate::LAUNCHERS {
        assert_eq!(
            fs::read(fixture.layout.launcher(name)).unwrap(),
            fs::read(previous.binary(LAUNCHER_BINARY)).unwrap()
        );
    }
    assert!(actual_ordinary_pending(fixture) == *pending);
    assert_prepared_ordinary(
        fixture,
        previous,
        fixture.layout.standalone().as_ref(),
        Some(pending),
    );
    assert_denied(fixture);
}

#[test]
fn historical_idle_recovers_waiting_standalone_and_retiring_forward_or_complete() {
    if !isolated("historical_idle_recovers_waiting_standalone_and_retiring_forward_or_complete") {
        return;
    }
    for case in [
        "waiting-mixed",
        "waiting-standby",
        "retiring-desktop",
        "retiring-complete",
        "retiring-ambiguous",
    ] {
        let fixture = historical_ordinary_fixture();
        let (previous, candidate, pending, probe) = if case == "retiring-desktop" {
            historical_desktop_pending_phase(&fixture, Phase::Retiring)
        } else {
            historical_standalone_pending(
                &fixture,
                if case.starts_with("waiting") {
                    Phase::Waiting
                } else {
                    Phase::Retiring
                },
                true,
            )
        };
        match case {
            "waiting-mixed" | "retiring-desktop" => {
                fs::copy(
                    candidate.binary(LAUNCHER_BINARY),
                    fixture.layout.launcher("svode"),
                )
                .unwrap();
            }
            "waiting-standby" => {
                install_fixture_launchers(&fixture, &candidate);
                fixture.layout.set_standalone(&candidate).unwrap();
            }
            "retiring-complete" => select_pending_candidate(&fixture, &candidate),
            "retiring-ambiguous" => {
                select_pending_candidate(&fixture, &candidate);
                fs::copy(
                    previous.binary(LAUNCHER_BINARY),
                    fixture.layout.launcher("svode"),
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        let receipt = snapshot(&completed(&fixture));
        let runtimes = runtime_fingerprints(&fixture);
        let old_current = identity(&fixture.layout.root().join(layout::CURRENT));
        let old_standby = fixture
            .layout
            .standalone()
            .as_ref()
            .map(|_| identity(&fixture.layout.root().join(layout::STANDALONE)));
        let first = snapshot(&fixture.layout.launcher("svode"));
        let before = installation_fingerprint(&fixture);
        if case == "retiring-desktop" {
            let live = File::open(fixture.layout.root()).unwrap();
            live.lock_shared().unwrap();
            assert!(!publish_historical_waiting(&fixture).unwrap());
            assert_eq!(installation_fingerprint(&fixture), before);
            drop(live);
        }
        let result = publish_historical_waiting(&fixture);
        if case == "retiring-ambiguous" {
            assert!(result.is_err());
            assert_eq!(installation_fingerprint(&fixture), before);
            assert!(!probe.exists());
            continue;
        }
        assert!(result.unwrap(), "{case}");
        assert_eq!(fixture.layout.active().unwrap().dir, candidate.dir);
        for name in crate::LAUNCHERS {
            assert_eq!(
                fs::read(fixture.layout.launcher(name)).unwrap(),
                fs::read(candidate.binary(LAUNCHER_BINARY)).unwrap()
            );
        }
        if candidate.record.kind == RuntimeKind::Standalone {
            assert_eq!(fixture.layout.standalone().unwrap().dir, candidate.dir);
        }
        assert!(!fixture.journal().exists());
        assert_eq!(snapshot(&fixture.layout.launcher("svode")), first); // known matching leaf not rewritten
        if case == "waiting-standby" || case == "retiring-complete" {
            assert_eq!(
                Some(identity(&fixture.layout.root().join(layout::STANDALONE))),
                old_standby
            );
        }
        if case == "retiring-complete" {
            assert_eq!(
                identity(&fixture.layout.root().join(layout::CURRENT)),
                old_current
            );
            assert!(!probe.exists());
        } else {
            assert_eq!(fs::read(probe).unwrap(), b"x");
        }
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(runtime_fingerprints(&fixture), runtimes);
        assert_prepared_ordinary(
            &fixture,
            &candidate,
            fixture.layout.standalone().as_ref(),
            None,
        );
        assert_denied(&fixture);
        assert_eq!(
            pending.phase == Phase::Retiring,
            case.starts_with("retiring")
        );
    }
}

#[test]
fn historical_idle_booting_restores_actual_previous_and_prior_standby_or_absence() {
    if !isolated("historical_idle_booting_restores_actual_previous_and_prior_standby_or_absence") {
        return;
    }
    for case in [
        "desktop-absent",
        "desktop-standby",
        "standalone-selected",
        "standalone-partial",
    ] {
        let fixture = historical_ordinary_fixture();
        if case == "desktop-standby" {
            let standby = ordinary_image(
                &fixture,
                RuntimeKind::Standalone,
                "0.0.20",
                b"retained standby",
            );
            fixture.layout.set_standalone(&standby).unwrap();
        }
        let (previous, candidate, pending, probe) = if case.starts_with("desktop") {
            historical_desktop_pending_phase(&fixture, Phase::Booting)
        } else {
            historical_standalone_pending(&fixture, Phase::Booting, true)
        };
        if case == "standalone-partial" {
            // Candidate standby was switched, current not yet; previous
            // launchers may already have begun exact rollback.
            install_fixture_launchers(&fixture, &candidate);
            fixture.layout.set_standalone(&candidate).unwrap();
            fs::copy(
                previous.binary(LAUNCHER_BINARY),
                fixture.layout.launcher("svode"),
            )
            .unwrap();
        } else {
            select_pending_candidate(&fixture, &candidate);
        }
        let receipt = snapshot(&completed(&fixture));
        let runtimes = runtime_fingerprints(&fixture);
        let standby = fixture
            .layout
            .standalone()
            .as_ref()
            .map(|_| identity(&fixture.layout.root().join(layout::STANDALONE)));
        let before = installation_fingerprint(&fixture);
        if case == "desktop-absent" {
            let live = File::open(fixture.layout.root()).unwrap();
            live.lock_shared().unwrap();
            assert!(!publish_historical_waiting(&fixture).unwrap());
            assert_eq!(installation_fingerprint(&fixture), before);
            drop(live);
        }
        assert!(!publish_historical_waiting(&fixture).unwrap(), "{case}");
        let mut failed = pending.clone();
        failed.fail(&interrupted_restart());
        assert_restored_pending(&fixture, &previous, &failed);
        assert!(!probe.exists()); // rollback never executes the replacement
        if case.starts_with("desktop") {
            assert_eq!(
                fixture
                    .layout
                    .standalone()
                    .as_ref()
                    .map(|_| identity(&fixture.layout.root().join(layout::STANDALONE))),
                standby
            );
        }
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(runtime_fingerprints(&fixture), runtimes);
        let exact_failure = installation_fingerprint(&fixture);
        assert!(!publish_historical_waiting(&fixture).unwrap()); // Failed exact restored is a no-op
        assert_eq!(installation_fingerprint(&fixture), exact_failure);
    }
}

#[test]
fn historical_idle_known_failed_partial_restores_only_prior_and_retains_failure_inode() {
    if !isolated(
        "historical_idle_known_failed_partial_restores_only_prior_and_retains_failure_inode",
    ) {
        return;
    }
    for case in [
        "desktop-restored",
        "desktop-partial",
        "standalone-previous-standby-new",
        "standalone-current-new-standby-old",
    ] {
        let fixture = historical_ordinary_fixture();
        let (previous, candidate, pending, probe) = if case.starts_with("desktop") {
            historical_desktop_pending_phase(&fixture, Phase::Failed)
        } else {
            historical_standalone_pending(&fixture, Phase::Failed, true)
        };
        match case {
            "desktop-restored" => {}
            "desktop-partial" => {
                select_pending_candidate(&fixture, &candidate);
                fs::copy(
                    previous.binary(LAUNCHER_BINARY),
                    fixture.layout.launcher("svode"),
                )
                .unwrap();
            }
            "standalone-previous-standby-new" => {
                install_fixture_launchers(&fixture, &candidate);
                fixture.layout.set_standalone(&candidate).unwrap();
                fs::copy(
                    previous.binary(LAUNCHER_BINARY),
                    fixture.layout.launcher("svode"),
                )
                .unwrap();
            }
            "standalone-current-new-standby-old" => {
                select_pending_candidate(&fixture, &candidate);
                install_fixture_launchers(&fixture, &previous);
                fixture.layout.set_standalone(&previous).unwrap();
            }
            _ => unreachable!(),
        }
        let slot = snapshot(&fixture.journal());
        let receipt = snapshot(&completed(&fixture));
        let runtimes = runtime_fingerprints(&fixture);
        let before = installation_fingerprint(&fixture);
        assert!(!publish_historical_waiting(&fixture).unwrap(), "{case}");
        if case == "desktop-restored" {
            assert_eq!(installation_fingerprint(&fixture), before);
        }
        assert_restored_pending(&fixture, &previous, &pending);
        assert_eq!(snapshot(&fixture.journal()), slot);
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(runtime_fingerprints(&fixture), runtimes);
        assert!(!probe.exists());
    }
}

#[test]
fn historical_idle_booting_rollback_recovers_each_durable_interrupted_effect() {
    use crate::update::legacy_completion::PublicationCheckpoint as At;
    if !isolated("historical_idle_booting_rollback_recovers_each_durable_interrupted_effect") {
        return;
    }
    for stop in ["svode", "svode-mcp", "standalone", "current", "phase"] {
        let fixture = historical_ordinary_fixture();
        let (previous, candidate, pending, probe) =
            historical_standalone_pending(&fixture, Phase::Booting, true);
        select_pending_candidate(&fixture, &candidate);
        let receipt = snapshot(&completed(&fixture));
        let slot = snapshot(&fixture.journal());
        let all_runtimes = runtime_fingerprints(&fixture);
        let path = match stop {
            "standalone" => fixture.layout.root().join(layout::STANDALONE),
            "current" => fixture.layout.root().join(layout::CURRENT),
            "phase" => fixture.journal(),
            _ => fixture.layout.launcher(stop),
        };
        let mut interrupted_effect = false;
        assert!(
            publish_historical_interrupted(&fixture, |at, actual| {
                if actual == path
                    && ((stop == "phase" && at == At::AfterPhaseRename)
                        || (stop != "phase" && at == At::AfterRename))
                {
                    interrupted_effect = true;
                    return Err(interrupted());
                }
                Ok(())
            })
            .is_err(),
            "{stop}"
        );
        assert!(interrupted_effect);
        let mut failed = pending.clone();
        failed.fail(&interrupted_restart());
        if stop == "phase" {
            assert!(actual_ordinary_pending(&fixture) == failed);
        } else {
            assert_eq!(snapshot(&fixture.journal()), slot);
        }
        let known_effect = identity(&path);
        assert!(!publish_historical_waiting(&fixture).unwrap(), "{stop}");
        assert_restored_pending(&fixture, &previous, &failed);
        assert_eq!(identity(&path), known_effect, "{stop}"); // no duplicate durable occurrence
        assert!(!probe.exists());
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(runtime_fingerprints(&fixture), all_runtimes);
    }
}

#[test]
fn historical_idle_rollback_unknown_standby_or_phase_write_remains_protected() {
    use crate::update::legacy_completion::PublicationCheckpoint as At;
    if !isolated("historical_idle_rollback_unknown_standby_or_phase_write_remains_protected") {
        return;
    }
    for change in [
        "standby-temp",
        "standby-post",
        "phase-slot",
        "phase-temp",
        "phase-post",
        "prior-image",
    ] {
        let fixture = historical_ordinary_fixture();
        let (previous, candidate, pending, _) =
            historical_standalone_pending(&fixture, Phase::Booting, true);
        select_pending_candidate(&fixture, &candidate);
        let slot = snapshot(&fixture.journal());
        let receipt = snapshot(&completed(&fixture));
        let mut changed = false;
        let mut unknown_temp = None;
        let mut altered_slot = None;
        assert!(
            publish_historical_interrupted(&fixture, |at, path| {
                let name = path.file_name().unwrap().to_string_lossy();
                let hit = match change {
                    "standby-temp" => at == At::BeforeRename && name.starts_with(".standalone."),
                    "standby-post" => at == At::AfterRename && name == layout::STANDALONE,
                    "phase-slot" => at == At::BeforePhaseWrite,
                    "phase-temp" => at == At::BeforePhaseRename,
                    "phase-post" => at == At::AfterPhaseRename,
                    "prior-image" => at == At::AfterRename && name == "svode",
                    _ => unreachable!(),
                };
                if !hit {
                    return Ok(());
                }
                changed = true;
                match change {
                    "standby-temp" => {
                        let target = fs::read_link(path).unwrap();
                        fs::remove_file(path).unwrap();
                        symlink(target, path).unwrap();
                        unknown_temp = Some((path.to_owned(), identity(path)));
                    }
                    "standby-post" => fixture.layout.set_standalone(&previous).unwrap(),
                    "phase-slot" => {
                        let directory = File::open(fixture.layout.root()).unwrap();
                        fixture
                            .layout
                            .write_pending_journal_at(
                                &directory,
                                &PendingJournal::Ordinary(pending.clone()),
                            )
                            .unwrap();
                        altered_slot = Some(snapshot(&fixture.journal()));
                    }
                    "phase-temp" => {
                        fs::write(path, b"torn phase write").unwrap();
                        unknown_temp = Some((path.to_owned(), identity(path)));
                    }
                    "phase-post" => fixture.layout.activate(&previous).unwrap(),
                    "prior-image" => fs::write(
                        previous.binary(crate::SERVER_BINARY),
                        b"prior image changed after effect",
                    )
                    .unwrap(),
                    _ => unreachable!(),
                }
                Ok(())
            })
            .is_err(),
            "{change}"
        );
        assert!(changed);
        if change == "phase-post" {
            let mut failed = pending.clone();
            failed.fail(&interrupted_restart());
            assert!(actual_ordinary_pending(&fixture) == failed);
        } else {
            assert_eq!(snapshot(&fixture.journal()), altered_slot.unwrap_or(slot));
        }
        if let Some((path, exact)) = unknown_temp {
            assert_eq!(identity(&path), exact);
        }
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_denied(&fixture);
    }
}

#[test]
fn historical_idle_known_native_write_and_partial_probe_failure_restore_before_failed() {
    if !isolated(
        "historical_idle_known_native_write_and_partial_probe_failure_restore_before_failed",
    ) {
        return;
    }
    // Exact native write failure before any rename. Non-root fixture
    // account cannot create a leaf in its verified read-only bin.
    if unsafe { libc::geteuid() } != 0 {
        for mixed in [false, true] {
            let fixture = historical_ordinary_fixture();
            let (previous, candidate, pending, probe) =
                historical_desktop_pending_phase(&fixture, Phase::Retiring);
            if mixed {
                fs::copy(
                    candidate.binary(LAUNCHER_BINARY),
                    fixture.layout.launcher("svode"),
                )
                .unwrap();
            }
            let receipt = snapshot(&completed(&fixture));
            let bin = fixture.layout.root().join("bin");
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o555)).unwrap();
            let current = identity(&fixture.layout.root().join(layout::CURRENT));
            let error = publish_historical_waiting(&fixture).unwrap_err();
            assert_eq!(error.code, "INSTALL_IO_ERROR");
            let mut failed = pending.clone();
            failed.fail(&error);
            assert!(actual_ordinary_pending(&fixture) == failed);
            let slot = snapshot(&fixture.journal());
            if mixed {
                // The exact prior restoration also failed before its
                // rename. Keep truthful Failed, not a fake restored cut.
                assert_eq!(
                    fs::read(fixture.layout.launcher("svode")).unwrap(),
                    fs::read(candidate.binary(LAUNCHER_BINARY)).unwrap()
                );
            } else {
                assert_restored_pending(&fixture, &previous, &failed);
            }
            assert_eq!(
                identity(&fixture.layout.root().join(layout::CURRENT)),
                current
            );
            assert_eq!(fs::read(&probe).unwrap(), b"x");
            fs::set_permissions(bin, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(!publish_historical_waiting(&fixture).unwrap());
            assert_restored_pending(&fixture, &previous, &failed);
            assert_eq!(snapshot(&fixture.journal()), slot);
            assert_eq!(snapshot(&completed(&fixture)), receipt);
            assert_eq!(fs::read(probe).unwrap(), b"x");
        }
    }
    // A known probe failure on a prior partial standalone forward cut
    // must use the actual standby-first failure restoration before prior
    // launcher restoration, never write a mismatched Waiting topology.
    let fixture = historical_ordinary_fixture();
    let (previous, candidate, pending, probe) =
        historical_standalone_pending(&fixture, Phase::Waiting, false);
    install_fixture_launchers(&fixture, &candidate);
    fixture.layout.set_standalone(&candidate).unwrap();
    let error = publish_historical_waiting(&fixture).unwrap_err();
    assert_eq!(error.code, "INSTALL_RUNTIME_START_FAILED");
    let mut failed = pending.clone();
    failed.fail(&error);
    assert_restored_pending(&fixture, &previous, &failed);
    assert_eq!(fs::read(probe).unwrap(), b"x");
}

fn native_prior_lease(fixture: &Bootstrap) -> RuntimeLease {
    let root = File::open(fixture.layout.root()).unwrap();
    root.lock_shared().unwrap();
    RuntimeLease(root)
}

fn stable_reservation_namespace(
    fixture: &Bootstrap,
) -> (
    (Vec<u8>, crate::ObservedIdentity),
    crate::ObservedIdentity,
    Option<crate::ObservedIdentity>,
    String,
    String,
    std::collections::BTreeMap<PathBuf, String>,
) {
    (
        snapshot(&completed(fixture)),
        identity(&fixture.layout.root().join(layout::CURRENT)),
        fixture
            .layout
            .standalone()
            .as_ref()
            .map(|_| identity(&fixture.layout.root().join(layout::STANDALONE))),
        crate::legacy_retirement::historical_tree_fingerprint(&fixture.layout.root().join("bin"))
            .unwrap(),
        crate::legacy_retirement::historical_tree_fingerprint(
            &fixture.layout.root().join(".legacy-retired"),
        )
        .unwrap(),
        runtime_fingerprints(fixture),
    )
}

#[test]
fn historical_restart_confirm_and_reserve_same_native_shared_lease() {
    if !isolated("historical_restart_confirm_and_reserve_same_native_shared_lease") {
        return;
    }
    for standalone in [false, true] {
        let fixture = historical_ordinary_fixture();
        let (pending, probe) = if standalone {
            let (_, _, pending, probe) =
                historical_standalone_pending(&fixture, Phase::Waiting, true);
            (pending, probe)
        } else {
            let standby = ordinary_image(
                &fixture,
                RuntimeKind::Standalone,
                "0.0.20",
                b"retained standby",
            );
            fixture.layout.set_standalone(&standby).unwrap();
            publication_pending(&fixture)
        };
        let lease = native_prior_lease(&fixture);
        let fd = lease.0.as_raw_fd();
        let stable = stable_reservation_namespace(&fixture);
        let pending_before = identity(&fixture.journal());
        let mut expected = pending.clone();
        expected.confirm("exact prior inventory".into());
        {
            let transaction = fixture.layout.installation_lock().unwrap();
            // Confirmation and reservation borrow this actual native shared
            // root descriptor; neither takes an idle lease or releases it.
            let read = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &lease.0)
                .unwrap();
            let confirmed = read
                .confirm_waiting(&fixture.layout, "exact prior inventory".into())
                .unwrap();
            assert!(confirmed.pending() == Some(&expected));
            assert!(actual_ordinary_pending(&fixture) == expected);
            assert_ne!(identity(&fixture.journal()).inode, pending_before.inode);
            assert_eq!(mode(&fixture.journal()), 0o600);
            assert_eq!(stable_reservation_namespace(&fixture), stable);
            assert!(fixture.layout.try_idle_installation().unwrap().is_none());

            let decided = confirmed
                .reserve_waiting(
                    &fixture.layout,
                    |token| {
                        assert_eq!(token, Some("exact prior inventory"));
                        let durable = actual_ordinary_pending(&fixture);
                        assert!(durable.phase == Phase::Retiring);
                        assert_eq!(durable.candidate, pending.candidate);
                        assert_eq!(durable.confirmation.as_deref(), token);
                        assert!(fixture.layout.try_idle_installation().unwrap().is_none());
                        assert_eq!(stable_reservation_namespace(&fixture), stable);
                        true
                    },
                    || panic!("confirmed work uses the actual decision, not has_work"),
                )
                .unwrap()
                .expect("exact Retiring handoff");
            expected.phase = Phase::Retiring;
            assert!(decided.pending() == Some(&expected));
            assert_eq!(
                decided.lineage(),
                completed_record(&fixture)
                    .migration_lineage_sha256
                    .as_deref()
                    .unwrap()
            );
            assert_eq!(
                runtime_id(decided.current()).unwrap(),
                pending.previous.as_deref().unwrap()
            );
            assert!(
                decided
                    .runtime(&pending.candidate)
                    .unwrap()
                    .image_sha256
                    .is_some()
            );
            assert_eq!(lease.0.as_raw_fd(), fd);
            assert!(fixture.layout.try_idle_installation().unwrap().is_none());
        }
        assert!(actual_ordinary_pending(&fixture) == expected);
        assert_eq!(stable_reservation_namespace(&fixture), stable);
        assert!(!probe.exists()); // no version probe, publication, or new runtime start
        assert!(fixture.layout.try_idle_installation().unwrap().is_none());
        drop(lease);
        assert_denied(&fixture);
        assert!(
            fixture
                .layout
                .confirm_update(&pending.candidate, "not enabled".into())
                .is_err()
        );
        assert!(
            fixture
                .layout
                .reserve_restart(
                    |_| panic!("no positive production decision"),
                    || panic!("no production callback")
                )
                .is_err()
        );
    }
}

#[test]
fn historical_restart_no_effect_work_phase_and_denied_confirmation_reset() {
    if !isolated("historical_restart_no_effect_work_phase_and_denied_confirmation_reset") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let lease = native_prior_lease(&fixture);
    {
        let transaction = fixture.layout.installation_lock().unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &lease.0)
            .unwrap();
        let before = installation_fingerprint(&fixture);
        assert!(
            read.reserve_waiting(
                &fixture.layout,
                |_| panic!("no pending"),
                || panic!("no pending")
            )
            .unwrap()
            .is_none()
        );
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &lease.0)
            .unwrap();
        assert!(
            read.confirm_waiting(&fixture.layout, "no candidate".into())
                .is_err()
        );
        assert_eq!(installation_fingerprint(&fixture), before);
    }
    drop(lease);
    let (pending, probe) = publication_pending(&fixture);
    let lease = native_prior_lease(&fixture);
    let stable = stable_reservation_namespace(&fixture);
    {
        let transaction = fixture.layout.installation_lock().unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &lease.0)
            .unwrap();
        let before = installation_fingerprint(&fixture);
        let calls = std::cell::Cell::new(0);
        assert!(
            read.reserve_waiting(
                &fixture.layout,
                |_| panic!("unconfirmed live work"),
                || {
                    calls.set(calls.get() + 1);
                    true
                }
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(installation_fingerprint(&fixture), before);

        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &lease.0)
            .unwrap();
        let confirmed = read
            .confirm_waiting(&fixture.layout, "stale inventory".into())
            .unwrap();
        let confirmed_slot = identity(&fixture.journal());
        let mut retiring_slot = None;
        assert!(
            confirmed
                .reserve_waiting(
                    &fixture.layout,
                    |token| {
                        assert_eq!(token, Some("stale inventory"));
                        assert!(actual_ordinary_pending(&fixture).phase == Phase::Retiring);
                        retiring_slot = Some(identity(&fixture.journal()));
                        assert_ne!(retiring_slot.as_ref().unwrap().inode, confirmed_slot.inode);
                        false
                    },
                    || panic!("confirmed denied decision must not query work first")
                )
                .unwrap()
                .is_none()
        );
        assert!(actual_ordinary_pending(&fixture) == pending);
        assert_ne!(
            identity(&fixture.journal()).inode,
            retiring_slot.unwrap().inode
        );
        assert_eq!(stable_reservation_namespace(&fixture), stable);

        // Without queued consent, an idle actual lifecycle decision receives
        // None and still persists Retiring before accepting.
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &lease.0)
            .unwrap();
        let retiring = read
            .reserve_waiting(
                &fixture.layout,
                |token| {
                    assert!(token.is_none());
                    assert!(actual_ordinary_pending(&fixture).phase == Phase::Retiring);
                    true
                },
                || false,
            )
            .unwrap()
            .unwrap();
        assert!(retiring.pending().unwrap().phase == Phase::Retiring);
        let before = installation_fingerprint(&fixture);
        assert!(
            retiring
                .reserve_waiting(
                    &fixture.layout,
                    |_| panic!("already retiring"),
                    || panic!("already retiring")
                )
                .unwrap()
                .is_none()
        );
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &lease.0)
            .unwrap();
        assert!(
            read.confirm_waiting(&fixture.layout, "already retiring".into())
                .is_err()
        );
        assert_eq!(installation_fingerprint(&fixture), before);
        assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    }
    assert!(!probe.exists());
    drop(lease);
    assert_denied(&fixture);

    for phase in [Phase::Booting, Phase::Failed] {
        let fixture = historical_ordinary_fixture();
        historical_desktop_pending_phase(&fixture, phase);
        let lease = native_prior_lease(&fixture);
        let transaction = fixture.layout.installation_lock().unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &lease.0)
            .unwrap();
        let before = installation_fingerprint(&fixture);
        assert!(
            read.reserve_waiting(
                &fixture.layout,
                |_| panic!("non-Waiting"),
                || panic!("non-Waiting")
            )
            .unwrap()
            .is_none()
        );
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &lease.0)
            .unwrap();
        assert!(
            read.confirm_waiting(&fixture.layout, "non-Waiting".into())
                .is_err()
        );
        assert_eq!(installation_fingerprint(&fixture), before);
    }
}

#[test]
fn historical_restart_refuses_mixed_selected_stale_or_unknown_validation() {
    use crate::update::legacy_completion::ReservationCheckpoint as At;
    if !isolated("historical_restart_refuses_mixed_selected_stale_or_unknown_validation") {
        return;
    }
    for change in [
        "mixed",
        "selected",
        "standby-swapped",
        "stale-pending",
        "stale-image",
        "has-work",
        "validation",
    ] {
        let fixture = historical_ordinary_fixture();
        let (previous, candidate, pending, probe) = if change == "standby-swapped" {
            historical_standalone_pending(&fixture, Phase::Waiting, true)
        } else {
            historical_desktop_pending_phase(&fixture, Phase::Waiting)
        };
        match change {
            "mixed" => fs::copy(
                candidate.binary(LAUNCHER_BINARY),
                fixture.layout.launcher("svode"),
            )
            .map(|_| ())
            .unwrap(),
            "selected" => select_pending_candidate(&fixture, &candidate),
            "standby-swapped" => {
                install_fixture_launchers(&fixture, &candidate);
                fixture.layout.set_standalone(&candidate).unwrap();
            }
            _ => {}
        }
        let lease = native_prior_lease(&fixture);
        let receipt = snapshot(&completed(&fixture));
        {
            let transaction = fixture.layout.installation_lock().unwrap();
            let read = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &lease.0)
                .unwrap();
            match change {
                "stale-pending" => fixture
                    .layout
                    .write_pending_journal_at(&lease.0, &PendingJournal::Ordinary(pending.clone()))
                    .unwrap(),
                "stale-image" => fs::write(
                    candidate.binary(crate::SERVER_BINARY),
                    b"unknown modified image",
                )
                .unwrap(),
                _ => {}
            }
            let before = installation_fingerprint(&fixture);
            let slot = snapshot(&fixture.journal());
            let result = match change {
                "has-work" => read.reserve_waiting(
                    &fixture.layout,
                    |_| panic!("unknown work decision"),
                    || {
                        // Actual callback boundary changed the prior selector.
                        fixture.layout.activate(&previous).unwrap();
                        true
                    },
                ),
                "validation" => read.reserve_waiting_with_interruption(
                    &fixture.layout,
                    |_| panic!("unknown validation cannot decide"),
                    || false,
                    || {
                        // The real native validator has run. Its evidence
                        // is no longer unchanged, so even a typed error is
                        // not a definitive Failed publication.
                        fs::write(
                            candidate.binary(crate::SERVER_BINARY),
                            b"changed during validation",
                        )
                        .unwrap();
                        Err(InstallError::new(
                            "INVALID_RUNTIME",
                            "fixture validation fault",
                        ))
                    },
                    |_, at, _| {
                        assert!(at != At::BeforeRename);
                        panic!("unknown validation must not write")
                    },
                ),
                _ => read.reserve_waiting(
                    &fixture.layout,
                    |_| panic!("refused prior cut"),
                    || panic!("refused prior cut"),
                ),
            };
            assert!(result.is_err(), "{change}");
            assert_eq!(snapshot(&fixture.journal()), slot, "{change}");
            if !matches!(change, "has-work" | "validation") {
                assert_eq!(installation_fingerprint(&fixture), before, "{change}");
            }
            if matches!(change, "mixed" | "selected" | "standby-swapped") {
                let read = fixture
                    .layout
                    .prepare_historical_ordinary(&transaction, &lease.0)
                    .unwrap();
                assert!(
                    read.confirm_waiting(&fixture.layout, "must not queue".into())
                        .is_err()
                );
                assert_eq!(installation_fingerprint(&fixture), before);
            }
            assert!(fixture.layout.try_idle_installation().unwrap().is_none());
        }
        assert!(!probe.exists());
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        drop(lease);
        assert_denied(&fixture);
    }
}

#[test]
fn historical_restart_fixture_known_validator_failure_uses_actual_failed_writer() {
    if !isolated("historical_restart_fixture_known_validator_failure_uses_actual_failed_writer") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let (pending, probe) = publication_pending(&fixture);
    let lease = native_prior_lease(&fixture);
    let stable = stable_reservation_namespace(&fixture);
    {
        let transaction = fixture.layout.installation_lock().unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &lease.0)
            .unwrap();
        let confirmed = read
            .confirm_waiting(&fixture.layout, "prior confirmation".into())
            .unwrap();
        let fault = InstallError::new("INVALID_RUNTIME", "injected known validator failure");
        let old_inode = identity(&fixture.journal()).inode;
        // This is a deterministic test-only typed validator fault after the
        // actual shared native validation, not a native image corruption.
        let result = confirmed.reserve_waiting_with_interruption(
            &fixture.layout,
            |_| panic!("known validation failure must not decide"),
            || panic!("confirmed"),
            || Err(fault.clone()),
            |phase, _, _| {
                assert!(phase == Phase::Failed);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(result.err().unwrap(), fault);
        let mut failed = pending.clone();
        failed.fail(&fault);
        assert!(actual_ordinary_pending(&fixture) == failed);
        assert_ne!(identity(&fixture.journal()).inode, old_inode);
        assert_eq!(stable_reservation_namespace(&fixture), stable);
        assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    }
    assert!(!probe.exists());
    drop(lease);
    assert_denied(&fixture);
}

#[test]
fn historical_restart_unknown_decision_cannot_reset_or_return_positive_handoff() {
    if !isolated("historical_restart_unknown_decision_cannot_reset_or_return_positive_handoff") {
        return;
    }
    for accepted in [true, false] {
        let fixture = historical_ordinary_fixture();
        let (pending, probe) = publication_pending(&fixture);
        let prior = fixture.layout.active().unwrap();
        let lease = native_prior_lease(&fixture);
        let receipt = snapshot(&completed(&fixture));
        {
            let transaction = fixture.layout.installation_lock().unwrap();
            let read = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &lease.0)
                .unwrap();
            let confirmed = read
                .confirm_waiting(&fixture.layout, "stale callback".into())
                .unwrap();
            let mut durable = None;
            let result = confirmed.reserve_waiting(
                &fixture.layout,
                |token| {
                    assert_eq!(token, Some("stale callback"));
                    let actual = actual_ordinary_pending(&fixture);
                    assert!(actual.phase == Phase::Retiring);
                    assert_eq!(actual.candidate, pending.candidate);
                    if accepted {
                        fixture.layout.activate(&prior).unwrap(); // same target, foreign selector identity
                    } else {
                        fixture
                            .layout
                            .write_pending_journal_at(&lease.0, &PendingJournal::Ordinary(actual))
                            .unwrap();
                    }
                    durable = Some(snapshot(&fixture.journal()));
                    accepted
                },
                || panic!("confirmed"),
            );
            assert!(result.is_err(), "decision={accepted}");
            assert_eq!(snapshot(&fixture.journal()), durable.unwrap());
            assert!(actual_ordinary_pending(&fixture).phase == Phase::Retiring);
            assert!(fixture.layout.try_idle_installation().unwrap().is_none());
        }
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert!(!probe.exists());
        drop(lease);
        assert_denied(&fixture);
    }
}

#[test]
fn historical_restart_confirmation_and_retiring_reset_exact_journal_interruption() {
    use crate::update::legacy_completion::ReservationCheckpoint as At;
    if !isolated("historical_restart_confirmation_and_retiring_reset_exact_journal_interruption") {
        return;
    }
    for change in [
        "confirm-temp",
        "confirm-post",
        "retiring-temp",
        "retiring-post",
        "reset-temp",
        "reset-post",
    ] {
        let fixture = historical_ordinary_fixture();
        let (pending, probe) = publication_pending(&fixture);
        let lease = native_prior_lease(&fixture);
        let stable = stable_reservation_namespace(&fixture);
        {
            let transaction = fixture.layout.installation_lock().unwrap();
            let read = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &lease.0)
                .unwrap();
            let mut affected = false;
            let mut unknown_temp = None;
            let mut observed_slot = None;
            let mut expected = pending.clone();
            if change.starts_with("confirm") {
                let slot = snapshot(&fixture.journal());
                let result = read.confirm_waiting_with_interruption(
                    &fixture.layout,
                    "confirmed".into(),
                    |at, path| {
                        if (change == "confirm-temp" && at == At::BeforeRename)
                            || (change == "confirm-post" && at == At::AfterRename)
                        {
                            affected = true;
                            if change == "confirm-temp" {
                                fs::write(path, b"torn confirmation").unwrap();
                                unknown_temp = Some((path.to_owned(), identity(path)));
                                return Ok(());
                            }
                            return Err(interrupted());
                        }
                        Ok(())
                    },
                );
                assert!(result.is_err());
                if change == "confirm-post" {
                    expected.confirm("confirmed".into());
                    assert!(actual_ordinary_pending(&fixture) == expected);
                } else {
                    assert_eq!(snapshot(&fixture.journal()), slot);
                }
            } else {
                let confirmed = read
                    .confirm_waiting(&fixture.layout, "confirmed".into())
                    .unwrap();
                expected.confirm("confirmed".into());
                let calls = std::cell::Cell::new(0);
                let result = confirmed.reserve_waiting_with_interruption(
                    &fixture.layout,
                    |token| {
                        assert_eq!(token, Some("confirmed"));
                        calls.set(calls.get() + 1);
                        false
                    },
                    || panic!("confirmed"),
                    || Ok(()),
                    |phase, at, path| {
                        let target_phase = if change.starts_with("retiring") {
                            Phase::Retiring
                        } else {
                            Phase::Waiting
                        };
                        let target_at = if change.ends_with("temp") {
                            At::BeforeRename
                        } else {
                            At::AfterRename
                        };
                        if phase == target_phase && at == target_at {
                            affected = true;
                            if change.ends_with("temp") {
                                observed_slot = Some(snapshot(&fixture.journal()));
                                fs::write(path, b"torn phase").unwrap();
                                unknown_temp = Some((path.to_owned(), identity(path)));
                                return Ok(());
                            }
                            return Err(interrupted());
                        }
                        Ok(())
                    },
                );
                assert!(result.is_err());
                if change.starts_with("reset") {
                    assert_eq!(calls.get(), 1);
                } else {
                    assert_eq!(calls.get(), 0);
                }
                match change {
                    "retiring-temp" => {}
                    "retiring-post" | "reset-temp" => expected.phase = Phase::Retiring,
                    "reset-post" => expected.confirmation = None,
                    _ => unreachable!(),
                }
                assert!(actual_ordinary_pending(&fixture) == expected, "{change}");
                if let Some(slot) = observed_slot {
                    assert_eq!(snapshot(&fixture.journal()), slot);
                }
            }
            assert!(affected, "{change}");
            if let Some((path, exact)) = unknown_temp {
                assert_eq!(identity(&path), exact);
            }
            assert!(fixture.layout.try_idle_installation().unwrap().is_none());
            assert_eq!(stable_reservation_namespace(&fixture), stable);
        }
        assert!(!probe.exists());
        drop(lease);
        assert_denied(&fixture);
    }
}
