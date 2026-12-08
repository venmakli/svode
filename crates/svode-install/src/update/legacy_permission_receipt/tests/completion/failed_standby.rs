//! Actual recovered Desktop Failed standby adjustment classification. Only
//! these isolated fixture authors write the proposed record/selector shape.

use std::collections::BTreeSet;

use super::standalone_author::{archive_source, install_prior_standalone};
use super::*;
use crate::host_inspection::{
    HistoricalStandbyAdjustment, HistoricalStandbySelection, HistoricalStandbyState as State,
    HistoricalStandbyTemporary,
};
use crate::update::legacy_completion::FailedStandbyCut as Cut;

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

fn write_adjustment(
    fixture: &Bootstrap,
    root: &File,
    failed: &Pending,
    mut adjustment: HistoricalStandbyAdjustment,
) -> Pending {
    adjustment.digest = adjustment.calculate_digest(failed).unwrap();
    let mut pending = failed.clone();
    pending.historical_standby_adjustment = Some(Box::new(adjustment));
    fixture
        .layout
        .write_pending_journal_at(root, &PendingJournal::Ordinary(pending.clone()))
        .unwrap();
    pending
}

pub(super) fn prepare_fixture() -> (Bootstrap, Runtime, Pending, tempfile::TempDir) {
    let fixture = historical_ordinary_fixture();
    let old = install_prior_standalone(&fixture, false, "0.0.13");
    let (_, _, failed) = pending_fixture(&fixture, Phase::Failed, "0.0.15");
    let archive = archive_source(&fixture);
    (fixture, old, failed, archive)
}

pub(super) fn assert_cut(
    fixture: &Bootstrap,
    transaction: &File,
    root: &File,
    failed: &Pending,
    cut: Cut,
    effective: &str,
    extras: &[&str],
) {
    let before = installation_fingerprint(fixture);
    let read = fixture
        .layout
        .prepare_historical_ordinary(transaction, root)
        .unwrap();
    assert_eq!(read.failed_standby_cut(), Some(cut));
    assert_eq!(read.effective_pending_standby(), Some(effective));
    assert_eq!(runtime_id(read.standalone().unwrap()).unwrap(), effective);
    assert_eq!(
        runtime_id(read.current()).unwrap(),
        failed.previous.as_deref().unwrap()
    );
    let mut original = read.pending().unwrap().clone();
    original.historical_standby_adjustment = None;
    assert!(original == *failed);
    let report = original
        .clone()
        .report(read.runtime(&original.candidate).unwrap().record.clone());
    assert_eq!(report.error, failed.error);
    assert!(!report.restarting);
    let mut retained = BTreeSet::from([
        failed.candidate.as_str(),
        failed.previous.as_deref().unwrap(),
        failed.standalone.as_deref().unwrap(),
    ]);
    retained.extend(extras.iter().copied());
    assert_eq!(read.retained_pending_runtime_ids(), retained);
    // Unresolved adjustments fence generic recovery; stable adjusted
    // Failed is a positively recovered no-effect ordinary state.
    let recovery = read.recover_idle(&fixture.layout);
    if cut == Cut::Stable {
        assert!(!recovery.unwrap());
    } else {
        assert!(recovery.is_err());
    }
    assert!(fixture.layout.guard_ordinary_pending().is_err());
    assert_eq!(installation_fingerprint(fixture), before);
}

#[test]
fn historical_failed_standby_actual_intent_stage_absence_rename_and_stable_read() {
    if !isolated("historical_failed_standby_actual_intent_stage_absence_rename_and_stable_read") {
        return;
    }
    let (fixture, old, failed, archive) = prepare_fixture();
    let receipt = snapshot(&completed(&fixture));
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let authored = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap()
        .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
        .unwrap();
    let candidate = authored.authored().unwrap().clone();
    let mut adjustment = authored
        .observation()
        .fixture_failed_standby_intent(&fixture.layout, &candidate)
        .unwrap();
    assert!(authored.observation().failed_standby_cut().is_none());
    let old_id = runtime_id(&old).unwrap();
    let new_id = runtime_id(&candidate).unwrap();
    assert_eq!(
        authored.observation().effective_pending_standby(),
        Some(old_id)
    );
    let runtimes = runtime_fingerprints(&fixture);
    write_adjustment(&fixture, &root, &failed, adjustment.clone());
    assert_cut(
        &fixture,
        &transaction,
        &root,
        &failed,
        Cut::Intent,
        old_id,
        &[new_id],
    );
    let before = installation_fingerprint(&fixture);
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    assert!(
        read.author_standalone_candidate(&fixture.layout, archive.path(), "0.0.16")
            .is_err()
    );
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    assert!(
        read.author_desktop_candidate(
            &fixture.layout,
            &DesktopRuntime {
                version: "0.0.16",
                ..fixture.desktop()
            }
        )
        .is_err()
    );
    assert_eq!(installation_fingerprint(&fixture), before);

    let temporary_name = ".standalone.abc";
    let temporary = fixture.layout.root().join(temporary_name);
    symlink(Path::new(layout::RUNTIMES).join(new_id), &temporary).unwrap();
    let unbound = installation_fingerprint(&fixture);
    assert!(
        fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .is_err()
    );
    assert_eq!(installation_fingerprint(&fixture), unbound); // no recovery of unbound stage
    let State::Intent { from, to } = adjustment.state.clone() else {
        unreachable!()
    };
    adjustment.state = State::Staged {
        from: from.clone(),
        to: to.clone(),
        temporary: HistoricalStandbyTemporary {
            name: temporary_name.into(),
            selector: identity(&temporary),
        },
    };
    write_adjustment(&fixture, &root, &failed, adjustment.clone());
    assert_cut(
        &fixture,
        &transaction,
        &root,
        &failed,
        Cut::Staged,
        old_id,
        &[new_id],
    );
    fs::remove_file(&temporary).unwrap();
    assert_cut(
        &fixture,
        &transaction,
        &root,
        &failed,
        Cut::StagedAbsent,
        old_id,
        &[new_id],
    );
    // A recreated same-target private symlink cannot satisfy the original
    // recorded stage. The fixture explicitly records a new stage below.
    symlink(Path::new(layout::RUNTIMES).join(new_id), &temporary).unwrap();
    let recreated = installation_fingerprint(&fixture);
    assert!(
        fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .is_err()
    );
    assert_eq!(installation_fingerprint(&fixture), recreated);
    adjustment.state = State::Staged {
        from,
        to: to.clone(),
        temporary: HistoricalStandbyTemporary {
            name: temporary_name.into(),
            selector: identity(&temporary),
        },
    };
    write_adjustment(&fixture, &root, &failed, adjustment.clone());
    let before_rename = identity(&temporary);
    let standby = fixture.layout.root().join(layout::STANDALONE);
    fs::rename(&temporary, &standby).unwrap(); // actual native same leaf rename in fixture
    assert!(layout::same_renamed_leaf(
        &before_rename,
        &identity(&standby)
    ));
    assert_cut(
        &fixture,
        &transaction,
        &root,
        &failed,
        Cut::Renamed,
        new_id,
        &[new_id],
    );
    adjustment.state = State::Stable {
        selected: HistoricalStandbySelection {
            runtime: to,
            selector: identity(&standby),
        },
    };
    write_adjustment(&fixture, &root, &failed, adjustment.clone());
    assert_cut(
        &fixture,
        &transaction,
        &root,
        &failed,
        Cut::Stable,
        new_id,
        &[new_id],
    );
    assert_eq!(snapshot(&completed(&fixture)), receipt);
    assert_eq!(runtime_fingerprints(&fixture), runtimes);
}

#[test]
fn historical_failed_standby_reader_retains_original_and_exact_next_effective_refs() {
    if !isolated("historical_failed_standby_reader_retains_original_and_exact_next_effective_refs")
    {
        return;
    }
    let (fixture, old, failed, archive) = prepare_fixture();
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let authored = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap()
        .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
        .unwrap();
    let candidate = authored.authored().unwrap().clone();
    let mut adjustment = authored
        .observation()
        .fixture_failed_standby_intent(&fixture.layout, &candidate)
        .unwrap();
    let State::Intent { to, .. } = adjustment.state.clone() else {
        unreachable!()
    };
    let standby = fixture.layout.root().join(layout::STANDALONE);
    // Only fixture authors can publish this committed shape (the actual
    // adjustment writer is the next leaf).
    fixture.layout.set_standalone(&candidate).unwrap();
    adjustment.state = State::Stable {
        selected: HistoricalStandbySelection {
            runtime: to,
            selector: identity(&standby),
        },
    };
    write_adjustment(&fixture, &root, &failed, adjustment);
    let mid_id = runtime_id(&candidate).unwrap();
    assert_cut(
        &fixture,
        &transaction,
        &root,
        &failed,
        Cut::Stable,
        mid_id,
        &[mid_id],
    );
    let next = ordinary_image(
        &fixture,
        RuntimeKind::Standalone,
        "0.0.16",
        b"later standby",
    );
    let mut adjustment = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap()
        .fixture_failed_standby_intent(&fixture.layout, &next)
        .unwrap();
    let next_id = runtime_id(&next).unwrap();
    write_adjustment(&fixture, &root, &failed, adjustment.clone());
    assert_cut(
        &fixture,
        &transaction,
        &root,
        &failed,
        Cut::Intent,
        mid_id,
        &[mid_id, next_id],
    );
    let State::Intent { from, to } = adjustment.state.clone() else {
        unreachable!()
    };
    let temp = fixture.layout.root().join(".standalone.def");
    symlink(Path::new(layout::RUNTIMES).join(&to.id), &temp).unwrap();
    adjustment.state = State::Staged {
        from,
        to: to.clone(),
        temporary: HistoricalStandbyTemporary {
            name: ".standalone.def".into(),
            selector: identity(&temp),
        },
    };
    write_adjustment(&fixture, &root, &failed, adjustment.clone());
    fs::rename(temp, &standby).unwrap();
    assert_cut(
        &fixture,
        &transaction,
        &root,
        &failed,
        Cut::Renamed,
        next_id,
        &[mid_id, next_id],
    );
    adjustment.state = State::Stable {
        selected: HistoricalStandbySelection {
            runtime: to,
            selector: identity(&standby),
        },
    };
    write_adjustment(&fixture, &root, &failed, adjustment);
    assert_cut(
        &fixture,
        &transaction,
        &root,
        &failed,
        Cut::Stable,
        next_id,
        &[next_id],
    );
    // Only the original Failed refs and final effective target are held
    // by the stable adjustment. Neither old generation has been deleted.
    assert!(old.dir.is_dir() && candidate.dir.is_dir());
}

#[test]
fn historical_failed_standby_schema_actual_ordinary_root_without_receipt_refuses() {
    let tmp = tempfile::tempdir().unwrap();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let layout = Layout::at(fs::canonicalize(tmp.path()).unwrap().join(".svode"));
    fs::create_dir(layout.root()).unwrap();
    fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o700)).unwrap();
    let transaction = layout.installation_lock().unwrap();
    let root = File::open(layout.root()).unwrap();
    let pending = crate::host_inspection::fixture_adjusted_pending();
    layout
        .write_pending_journal_at(&root, &PendingJournal::Ordinary(pending))
        .unwrap();
    let before = crate::legacy_retirement::historical_tree_fingerprint(layout.root()).unwrap();
    assert!(layout.guard_ordinary_pending().is_err());
    assert!(
        layout
            .prepare_historical_ordinary(&transaction, &root)
            .is_err()
    );
    assert_eq!(
        crate::legacy_retirement::historical_tree_fingerprint(layout.root()).unwrap(),
        before
    );
}

#[test]
fn historical_failed_standby_rejects_wrong_fixed_binding_even_with_valid_digest() {
    if !isolated("historical_failed_standby_rejects_wrong_fixed_binding_even_with_valid_digest") {
        return;
    }
    let (fixture, _, failed, archive) = prepare_fixture();
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let authored = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap()
        .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
        .unwrap();
    let candidate = authored.authored().unwrap().clone();
    let original = authored
        .observation()
        .fixture_failed_standby_intent(&fixture.layout, &candidate)
        .unwrap();
    for change in [
        "root",
        "parent",
        "runtime-parent",
        "receipt",
        "lineage",
        "current",
        "failed",
        "old",
        "launchers",
        "retired",
        "to",
        "from",
    ] {
        let mut adjustment = original.clone();
        match change {
            "root" => adjustment.layout.directory.inode += 1,
            "parent" => adjustment.layout.transaction_parent.inode += 1,
            "runtime-parent" => adjustment.runtime_parent.inode += 1,
            "receipt" => adjustment.receipt.identity.inode += 1,
            "lineage" => adjustment.lineage = "e".repeat(64),
            "current" => adjustment.current.selector.inode += 1,
            "failed" => adjustment.failed_candidate.physical_sha256 = "e".repeat(64),
            "old" => adjustment.original_standby.physical_sha256 = "e".repeat(64),
            "launchers" => {
                adjustment
                    .launchers
                    .leaves
                    .get_mut("svode")
                    .unwrap()
                    .identity
                    .inode += 1
            }
            "retired" => adjustment.retirement_sha256 = "e".repeat(64),
            "to" => {
                let State::Intent { to, .. } = &mut adjustment.state else {
                    unreachable!()
                };
                to.physical_sha256 = "e".repeat(64);
            }
            "from" => {
                let State::Intent { from, .. } = &mut adjustment.state else {
                    unreachable!()
                };
                from.selector.inode += 1;
            }
            _ => unreachable!(),
        }
        let pending = write_adjustment(&fixture, &root, &failed, adjustment);
        assert!(
            matches!(PendingJournal::decode(&fs::read(fixture.journal()).unwrap()), Ok(PendingJournal::Ordinary(actual)) if actual == pending)
        );
        let before = installation_fingerprint(&fixture);
        assert!(
            fixture
                .layout
                .prepare_historical_ordinary(&transaction, &root)
                .is_err(),
            "{change}"
        );
        assert_eq!(installation_fingerprint(&fixture), before, "{change}");
    }
    let pending = write_adjustment(&fixture, &root, &failed, original);
    let mut changed = pending;
    changed.error = Some("replacement failure text".into());
    fixture
        .layout
        .write_pending_journal_at(&root, &PendingJournal::Ordinary(changed))
        .unwrap();
    assert!(
        fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .is_err()
    ); // original failure seal
}

#[test]
fn historical_failed_standby_refuses_unrelated_valid_selection_and_replaced_same_bytes() {
    if !isolated(
        "historical_failed_standby_refuses_unrelated_valid_selection_and_replaced_same_bytes",
    ) {
        return;
    }
    for change in [
        "unexpected-standby",
        "same-old-selection",
        "same-renamed-target",
        "original-image",
        "current",
        "launcher",
    ] {
        let (fixture, old, failed, archive) = prepare_fixture();
        // A separate valid same-lineage generation is not authorized by
        // either the original failure or this adjustment's exact target.
        let foreign = ordinary_image(
            &fixture,
            RuntimeKind::Standalone,
            "0.0.15",
            b"unrelated standby",
        );
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
            .unwrap();
        let candidate = authored.authored().unwrap().clone();
        let mut adjustment = authored
            .observation()
            .fixture_failed_standby_intent(&fixture.layout, &candidate)
            .unwrap();
        let standby = fixture.layout.root().join(layout::STANDALONE);
        if change == "same-renamed-target" {
            let State::Intent { from, to } = adjustment.state.clone() else {
                unreachable!()
            };
            let temp = fixture.layout.root().join(".standalone.abc");
            symlink(Path::new(layout::RUNTIMES).join(&to.id), &temp).unwrap();
            adjustment.state = State::Staged {
                from,
                to,
                temporary: HistoricalStandbyTemporary {
                    name: ".standalone.abc".into(),
                    selector: identity(&temp),
                },
            };
            write_adjustment(&fixture, &root, &failed, adjustment.clone());
            fs::rename(temp, &standby).unwrap();
            assert_eq!(
                fixture
                    .layout
                    .prepare_historical_ordinary(&transaction, &root)
                    .unwrap()
                    .failed_standby_cut(),
                Some(Cut::Renamed)
            );
            fixture.layout.set_standalone(&candidate).unwrap(); // different physical leaf, exact same logical target
        } else {
            write_adjustment(&fixture, &root, &failed, adjustment);
            match change {
                "unexpected-standby" => fixture.layout.set_standalone(&foreign).unwrap(),
                "same-old-selection" => fixture.layout.set_standalone(&old).unwrap(),
                "original-image" => {
                    // Identical record bytes in a different physical inode.
                    let record = old.dir.join(layout::RECORD);
                    let bytes = fs::read(&record).unwrap();
                    let replacement = old.dir.join("replacement");
                    fs::write(&replacement, bytes).unwrap();
                    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o600)).unwrap();
                    fs::rename(replacement, record).unwrap();
                }
                "current" => fixture
                    .layout
                    .activate(&fixture.layout.active().unwrap())
                    .unwrap(),
                "launcher" => {
                    let launcher = fixture.layout.launcher("svode");
                    fs::write(&launcher, fs::read(&launcher).unwrap()).unwrap(); // same bytes, changed physical metadata
                }
                _ => unreachable!(),
            }
        }
        let before = installation_fingerprint(&fixture);
        assert!(
            fixture
                .layout
                .prepare_historical_ordinary(&transaction, &root)
                .is_err(),
            "{change}"
        );
        assert_eq!(installation_fingerprint(&fixture), before, "{change}");
    }
}

#[test]
fn historical_failed_standby_bound_native_stage_coexists_only_with_exact_borrowed_journal() {
    if !isolated(
        "historical_failed_standby_bound_native_stage_coexists_only_with_exact_borrowed_journal",
    ) {
        return;
    }
    let (fixture, _, failed, archive) = prepare_fixture();
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let authored = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap()
        .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
        .unwrap();
    let candidate = authored.authored().unwrap().clone();
    let mut adjustment = authored
        .observation()
        .fixture_failed_standby_intent(&fixture.layout, &candidate)
        .unwrap();
    let State::Intent { from, to } = adjustment.state.clone() else {
        unreachable!()
    };
    let temp = fixture.layout.root().join(".standalone.abc");
    symlink(Path::new(layout::RUNTIMES).join(&to.id), &temp).unwrap();
    adjustment.state = State::Staged {
        from,
        to,
        temporary: HistoricalStandbyTemporary {
            name: ".standalone.abc".into(),
            selector: identity(&temp),
        },
    };
    let pending = write_adjustment(&fixture, &root, &failed, adjustment);
    let old_journal = snapshot(&fixture.journal());
    for change_stage in [false, true] {
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        let mut checked = false;
        let mut stage = None;
        let result = fixture.layout.write_pending_journal_checked(
            &root,
            &PendingJournal::Ordinary(pending.clone()),
            false,
            |journal| {
                if change_stage {
                    let target = fs::read_link(&temp).unwrap();
                    fs::remove_file(&temp).unwrap();
                    symlink(target, &temp).unwrap();
                }
                stage = Some(identity(&temp));
                checked = true;
                let observed = read.require_staged_journal(&fixture.layout, journal);
                assert_eq!(observed.is_ok(), !change_stage);
                Err(interrupted()) // fixture never commits another journal occurrence
            },
        );
        assert!(result.is_err() && checked);
        assert_eq!(snapshot(&fixture.journal()), old_journal);
        assert_eq!(identity(&temp), stage.unwrap()); // not the journal writer's leaf
    }
}
