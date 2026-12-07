//! Isolated native symlink/descriptor/recovery fixtures. No actual installed
//! root, network request, reboot or candidate launch.

use super::*;
use crate::legacy_transition::UNSEALED_INTENT;
use crate::{LegacyReceiptAdvance, resolve_launch, take_desktop_ownership};

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

fn advance(
    fixture: &Bootstrap,
    provider: &mut impl LegacyConfigTargetProvider,
    boot: char,
) -> Result<LegacyReceiptAdvance, InstallError> {
    fixture.layout.advance_selected_receipt_with_pins(
        &fixture.desktop(),
        provider,
        || Ok(boot_generation(boot)),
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

fn identity(path: &Path) -> crate::ObservedIdentity {
    crate::ObservedIdentity::from(&fs::symlink_metadata(path).unwrap())
}

fn stage_path(fixture: &Bootstrap) -> PathBuf {
    fixture
        .layout
        .root()
        .join(transition(fixture).selection.unwrap().stage.leaf)
}

fn current(fixture: &Bootstrap) -> PathBuf {
    fixture.layout.root().join("current")
}

fn snapshot(fixture: &Bootstrap) -> (Vec<u8>, crate::ObservedIdentity, crate::ObservedIdentity) {
    (
        fs::read(fixture.journal()).unwrap(),
        identity(&fixture.journal()),
        identity(fixture.layout.root()),
    )
}

fn assert_denied(fixture: &Bootstrap) {
    let candidate = fixture
        .layout
        .runtime_dir(&transition(fixture).candidate.unwrap().id);
    assert!(
        fixture
            .layout
            .serving_bundle(&candidate.join("bin").join(crate::SERVER_BINARY), None)
            .is_err()
    );
    assert!(resolve_launch(&fixture.layout, "svode").is_err());
    assert!(fixture.layout.apply_idle_update().is_err());
    assert!(fixture.layout.install_status().is_err());
    assert!(
        fixture
            .layout
            .publish_restart(
                "not-a-restart",
                RuntimeLease(File::open(fixture.layout.root()).unwrap())
            )
            .is_err()
    );
    assert!(take_desktop_ownership(&fixture.layout, &fixture.desktop()).is_err());
    assert!(fixture.layout.guard_ordinary_pending().is_err());
    assert!(fixture.layout.guard_stable_retirement().is_err());
}

#[test]
fn legacy_receipt_selection_exact_native_move_and_read_only_reopen() {
    if !isolated("legacy_receipt_selection_exact_native_move_and_read_only_reopen") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    fs::create_dir(&provider.config_path).unwrap();
    fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o775)).unwrap();
    let before_receipt = transition(&fixture).catalog_receipt;
    assert_eq!(
        advance(&fixture, &mut provider, 'a').unwrap(),
        LegacyReceiptAdvance::AwaitingRestart
    );
    let b0 = transition(&fixture);
    let recorded = b0.selection.as_ref().unwrap();
    assert_eq!(recorded.activation_intent, UNSEALED_INTENT);
    assert_eq!(recorded.selection_seal, UNSEALED_CONTINUITY);
    let stage = stage_path(&fixture);
    let staged = identity(&stage);
    let target = fs::read_link(&stage).unwrap();
    assert_eq!(
        target,
        Path::new("runtimes").join(&b0.candidate.as_ref().unwrap().id)
    );
    assert!(fs::symlink_metadata(current(&fixture)).is_err());
    let same = snapshot(&fixture);
    assert_eq!(
        advance(&fixture, &mut provider, 'a').unwrap(),
        LegacyReceiptAdvance::AwaitingRestart
    );
    assert_eq!(snapshot(&fixture), same);
    assert_eq!(mode(&provider.config_path), 0o775);
    assert_eq!(
        advance(&fixture, &mut provider, 'b').unwrap(),
        LegacyReceiptAdvance::PreparedSelected
    );
    let selected = transition(&fixture);
    let selection = selected.selection.as_ref().unwrap();
    assert_eq!(selection.stage, recorded.stage);
    assert_eq!(selection.activation_intent.len(), 128);
    assert_eq!(
        &selection.activation_intent[..64],
        boot_generation('b').generation_sha256
    );
    assert_ne!(selection.selection_seal, UNSEALED_CONTINUITY);
    assert_eq!(selected.continuity_seal, b0.continuity_seal);
    assert_eq!(selected.catalog_receipt, before_receipt);
    assert_eq!(selected.candidate, b0.candidate);
    assert_eq!(selected.stable_retirement, b0.stable_retirement);
    assert!(fs::symlink_metadata(&stage).is_err());
    assert_eq!(fs::read_link(current(&fixture)).unwrap(), target);
    let now = identity(&current(&fixture));
    let mut expected = staged;
    expected.changed = now.changed;
    assert_eq!(now, expected);
    assert_eq!(mode(&provider.config_path), 0o755);
    let prepared = snapshot(&fixture);
    assert_denied(&fixture);
    assert_eq!(
        advance(&fixture, &mut provider, 'b').unwrap(),
        LegacyReceiptAdvance::PreparedSelected
    );
    assert_eq!(snapshot(&fixture), prepared);
    assert!(advance(&fixture, &mut provider, 'c').is_err());
    assert_eq!(snapshot(&fixture), prepared);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_receipt_selection_exact_no_effect_intent_recovery() {
    if !isolated("legacy_receipt_selection_exact_no_effect_intent_recovery") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    fs::create_dir(&provider.config_path).unwrap();
    fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o775)).unwrap();
    advance(&fixture, &mut provider, 'a').unwrap();
    let stage = stage_path(&fixture);
    let sealed_b0 = snapshot(&fixture);
    // Fail before any intent write; a same-B1 attempt may reobserve.
    provider.refuse_observation = true;
    assert!(advance(&fixture, &mut provider, 'b').is_err());
    assert_eq!(snapshot(&fixture), sealed_b0);
    provider.refuse_observation = false;
    let mut offline = OfflineFixture {
        provider,
        before: |_: &LegacyReceiptScope| {
            if transition(&fixture).selection.unwrap().activation_intent != UNSEALED_INTENT {
                return Err(interrupted());
            }
            Ok(())
        },
    };
    assert!(advance(&fixture, &mut offline, 'b').is_err());
    let intent = transition(&fixture).selection.unwrap();
    assert_ne!(intent.activation_intent, UNSEALED_INTENT);
    assert_eq!(intent.selection_seal, UNSEALED_CONTINUITY);
    assert!(stage.is_symlink());
    assert!(fs::symlink_metadata(current(&fixture)).is_err());
    let durable = snapshot(&fixture);
    assert_eq!(durable.0.len(), sealed_b0.0.len());
    assert_eq!(durable.1.inode, sealed_b0.1.inode);
    assert_eq!(durable.2, sealed_b0.2);
    let mut provider = offline.provider;
    assert_eq!(mode(&provider.config_path), 0o755);
    fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(advance(&fixture, &mut provider, 'b').is_err());
    assert_eq!(mode(&provider.config_path), 0o775); // no second repair after intent
    assert_eq!(snapshot(&fixture), durable);
    fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o755)).unwrap();
    provider.wrong_account = true;
    assert!(advance(&fixture, &mut provider, 'b').is_err());
    provider.wrong_account = false;
    provider.refuse_observation = true;
    assert!(advance(&fixture, &mut provider, 'b').is_err());
    provider.refuse_observation = false;
    assert!(advance(&fixture, &mut provider, 'c').is_err());
    assert!(advance(&fixture, &mut provider, 'a').is_err());
    assert_eq!(snapshot(&fixture), durable);
    assert_eq!(
        advance(&fixture, &mut provider, 'b').unwrap(),
        LegacyReceiptAdvance::PreparedSelected
    );
    assert_denied(&fixture);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_receipt_selection_known_effect_without_seal_never_adopted() {
    if !isolated("legacy_receipt_selection_known_effect_without_seal_never_adopted") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    advance(&fixture, &mut provider, 'a').unwrap();
    let stage = stage_path(&fixture);
    let staged = identity(&stage);
    let mut offline = OfflineFixture {
        provider,
        before: |_: &LegacyReceiptScope| {
            if current(&fixture).is_symlink() {
                return Err(interrupted());
            }
            Ok(())
        },
    };
    assert!(advance(&fixture, &mut offline, 'b').is_err());
    assert!(current(&fixture).is_symlink());
    assert!(fs::symlink_metadata(stage).is_err());
    assert_eq!(identity(&current(&fixture)).inode, staged.inode);
    let selected = transition(&fixture).selection.unwrap();
    assert_ne!(selected.activation_intent, UNSEALED_INTENT);
    assert_eq!(selected.selection_seal, UNSEALED_CONTINUITY);
    let gap = snapshot(&fixture);
    let mut provider = offline.provider;
    assert!(advance(&fixture, &mut provider, 'b').is_err());
    assert!(provider.prepare().is_err());
    assert_denied(&fixture);
    assert_eq!(snapshot(&fixture), gap);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_receipt_selection_foreign_or_unbound_alias_refused() {
    if !isolated("legacy_receipt_selection_foreign_or_unbound_alias_refused") {
        return;
    }
    for case in [
        "unbound-residue",
        "foreign-current",
        "foreign-stage",
        "standalone",
        "retargeted-stage",
    ] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = prepare(&fixture, &acquisitions, &recovered);
        if case == "unbound-residue" {
            // A failed observation when the new stage already exists and
            // is not yet bound leaves strict refusal, not automatic adoption.
            let mut offline = OfflineFixture {
                provider,
                before: |_: &LegacyReceiptScope| {
                    if fs::read_dir(fixture.layout.root()).unwrap().any(|entry| {
                        entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".legacy-selection-")
                    }) {
                        return Err(interrupted());
                    }
                    Ok(())
                },
            };
            assert!(advance(&fixture, &mut offline, 'a').is_err());
            provider = offline.provider;
            assert!(transition(&fixture).selection.is_none());
            assert!(fs::symlink_metadata(current(&fixture)).is_err());
            let unchanged = snapshot(&fixture);
            assert!(advance(&fixture, &mut provider, 'a').is_err());
            assert_eq!(snapshot(&fixture), unchanged);
            continue;
        }
        advance(&fixture, &mut provider, 'a').unwrap();
        let stage = stage_path(&fixture);
        let target = fs::read_link(&stage).unwrap();
        let foreign = match case {
            "foreign-current" => {
                symlink(&target, current(&fixture)).unwrap();
                current(&fixture)
            }
            "standalone" => {
                let path = fixture.layout.root().join("standalone");
                symlink(&target, &path).unwrap();
                path
            }
            "foreign-stage" | "retargeted-stage" => {
                // Keep the original inode occupied, even on filesystems
                // which immediately recycle just-unlinked symlinks.
                fs::rename(&stage, fixture.layout.root().join("unknown")).unwrap();
                symlink(
                    if case == "foreign-stage" {
                        &target
                    } else {
                        Path::new("runtimes/unknown")
                    },
                    &stage,
                )
                .unwrap();
                stage
            }
            _ => unreachable!(),
        };
        let before = snapshot(&fixture);
        let foreign_identity = identity(&foreign);
        let foreign_target = fs::read_link(&foreign).unwrap();
        assert!(advance(&fixture, &mut provider, 'b').is_err());
        assert_eq!(snapshot(&fixture), before);
        assert_eq!(identity(&foreign), foreign_identity);
        assert_eq!(fs::read_link(&foreign).unwrap(), foreign_target);
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn legacy_receipt_selection_partial_or_changed_proof_refused() {
    if !isolated("legacy_receipt_selection_partial_or_changed_proof_refused") {
        return;
    }
    for case in [
        "intent",
        "selection-seal",
        "account",
        "host",
        "known-live",
        "installed-source",
        "config-new",
        "root",
        "candidate",
        "selected-root",
        "selected-config",
        "selected-alias",
    ] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = prepare(&fixture, &acquisitions, &recovered);
        advance(&fixture, &mut provider, 'a').unwrap();
        // Torn intent is an incomplete non-placeholder before selection.
        if case == "intent" {
            let mut record = transition(&fixture);
            record
                .selection
                .as_mut()
                .unwrap()
                .activation_intent
                .replace_range(..1, "f");
            let pending = PendingJournal::Legacy(Box::new(LegacyPendingRecord {
                legacy_transition: record,
            }));
            fs::write(fixture.journal(), serde_json::to_vec(&pending).unwrap()).unwrap();
        } else if case == "selection-seal" {
            advance(&fixture, &mut provider, 'b').unwrap();
            let mut record = transition(&fixture);
            record
                .selection
                .as_mut()
                .unwrap()
                .selection_seal
                .replace_range(..1, "0");
            // Force a wrong seal even if this character was already zero.
            record
                .selection
                .as_mut()
                .unwrap()
                .selection_seal
                .replace_range(
                    1..2,
                    if transition(&fixture)
                        .selection
                        .unwrap()
                        .selection_seal
                        .as_bytes()[1]
                        == b'0'
                    {
                        "f"
                    } else {
                        "0"
                    },
                );
            let pending = PendingJournal::Legacy(Box::new(LegacyPendingRecord {
                legacy_transition: record,
            }));
            fs::write(fixture.journal(), serde_json::to_vec(&pending).unwrap()).unwrap();
        } else {
            if case.starts_with("selected-") {
                advance(&fixture, &mut provider, 'b').unwrap();
            }
            match case {
                "account" => provider.wrong_account = true,
                "host" => provider.wrong_host = true,
                "known-live" => provider.refuse_observation = true,
                "installed-source" => {
                    fs::write(fixture.bin.join(crate::LAUNCHER_BINARY), b"changed").unwrap()
                }
                "config-new" | "selected-config" => {
                    fs::create_dir(&provider.config_path).unwrap();
                    fs::set_permissions(&provider.config_path, fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
                "root" | "selected-root" => {
                    let residue = fixture.layout.root().join("transient");
                    fs::write(&residue, b"changed topology").unwrap();
                    // No dependence on timestamp resolution: leave residue.
                }
                "selected-alias" => {
                    // Move the exact current inode away and restore it.
                    // The selected physical location is again correct but
                    // the durable full root/alias timestamp proof is not.
                    let away = fixture.layout.root().join("temporarily-unselected");
                    std::thread::sleep(Duration::from_millis(5));
                    fs::rename(current(&fixture), &away).unwrap();
                    fs::rename(&away, current(&fixture)).unwrap();
                }
                "candidate" => {
                    let candidate = transition(&fixture).candidate.unwrap();
                    fs::write(
                        fixture.layout.runtime_dir(&candidate.id).join("bin/svode"),
                        b"changed",
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }
        }
        let before = snapshot(&fixture);
        assert!(advance(&fixture, &mut provider, 'b').is_err(), "{case}");
        assert_eq!(snapshot(&fixture), before, "{case}");
        assert_eq!(
            current(&fixture).is_symlink(),
            case == "selection-seal" || case.starts_with("selected-"),
            "{case}"
        );
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn legacy_receipt_selection_lost_postseal_readback_reopens_without_write() {
    if !isolated("legacy_receipt_selection_lost_postseal_readback_reopens_without_write") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    advance(&fixture, &mut provider, 'a').unwrap();
    let mut offline = OfflineFixture {
        provider,
        before: |_: &LegacyReceiptScope| {
            if transition(&fixture).selection.unwrap().selection_seal != UNSEALED_CONTINUITY {
                return Err(interrupted());
            }
            Ok(())
        },
    };
    assert!(advance(&fixture, &mut offline, 'b').is_err());
    assert!(current(&fixture).is_symlink());
    let sealed = snapshot(&fixture);
    let mut provider = offline.provider;
    assert_eq!(
        advance(&fixture, &mut provider, 'b').unwrap(),
        LegacyReceiptAdvance::PreparedSelected
    );
    assert_eq!(snapshot(&fixture), sealed);
    assert_denied(&fixture);
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_receipt_selection_old_sealed_schema_cannot_retrofit() {
    if !isolated("legacy_receipt_selection_old_sealed_schema_cannot_retrofit") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    advance_fixture(&fixture, &mut provider, &boot_generation('a')).unwrap();
    let before = snapshot(&fixture);
    assert!(transition(&fixture).selection.is_none());
    assert!(advance(&fixture, &mut provider, 'b').is_err());
    assert_eq!(snapshot(&fixture), before);
    assert!(fs::symlink_metadata(current(&fixture)).is_err());
    assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_receipt_selection_native_exclusive_rename_never_replaces_symlink() {
    if !isolated("legacy_receipt_selection_native_exclusive_rename_never_replaces_symlink") {
        return;
    }
    let fixture = Bootstrap::synthetic();
    let acquisitions = AtomicUsize::new(0);
    let recovered = AtomicUsize::new(0);
    let mut provider = prepare(&fixture, &acquisitions, &recovered);
    advance(&fixture, &mut provider, 'a').unwrap();
    let stage = stage_path(&fixture);
    let target = fs::read_link(&stage).unwrap();
    symlink(&target, current(&fixture)).unwrap();
    let before = snapshot(&fixture);
    let original = identity(&stage);
    let foreign = identity(&current(&fixture));
    let directory = File::open(fixture.layout.root()).unwrap();
    let src = CString::new(stage.file_name().unwrap().as_encoded_bytes()).unwrap();
    let dst = CString::new("current").unwrap();
    assert!(legacy_retirement::rename_exclusive(&directory, &src, &directory, &dst).is_err());
    assert_eq!(identity(&stage), original);
    assert_eq!(identity(&current(&fixture)), foreign);
    assert_eq!(snapshot(&fixture), before);
    assert!(advance(&fixture, &mut provider, 'b').is_err());
    assert_eq!(snapshot(&fixture), before);
}

#[test]
fn legacy_receipt_selection_postmove_transient_topology_changes_are_not_sealed() {
    if !isolated("legacy_receipt_selection_postmove_transient_topology_changes_are_not_sealed") {
        return;
    }
    for case in ["root", "candidate"] {
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = prepare(&fixture, &acquisitions, &recovered);
        advance(&fixture, &mut provider, 'a').unwrap();
        let changed = std::cell::Cell::new(false);
        let mut offline = OfflineFixture {
            provider,
            before: |_: &LegacyReceiptScope| {
                if current(&fixture).is_symlink() && !changed.get() {
                    std::thread::sleep(Duration::from_millis(5));
                    if case == "root" {
                        let alias = fixture.layout.root().join("standalone");
                        symlink(fs::read_link(current(&fixture)).unwrap(), &alias).unwrap();
                        fs::remove_file(&alias).unwrap();
                    } else {
                        let candidate = transition(&fixture).candidate.unwrap();
                        let path = fixture.layout.runtime_dir(&candidate.id).join("bin/svode");
                        let original_mode = mode(&path);
                        fs::set_permissions(
                            &path,
                            fs::Permissions::from_mode(original_mode ^ 0o100),
                        )
                        .unwrap();
                        fs::set_permissions(&path, fs::Permissions::from_mode(original_mode))
                            .unwrap();
                    }
                    changed.set(true);
                }
                Ok(())
            },
        };
        assert!(advance(&fixture, &mut offline, 'b').is_err());
        assert!(changed.get());
        assert!(current(&fixture).is_symlink());
        assert_eq!(
            transition(&fixture).selection.unwrap().selection_seal,
            UNSEALED_CONTINUITY
        );
        let interrupted = snapshot(&fixture);
        let mut provider = offline.provider;
        assert!(advance(&fixture, &mut provider, 'b').is_err());
        assert_eq!(snapshot(&fixture), interrupted);
        assert_denied(&fixture);
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }
}
