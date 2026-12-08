//! Actual exact read-only GC inventory on the reserved historical reader.
use super::standalone_author::{UnchangedSelection, install_prior_standalone};
use super::*;
use crate::host_inspection::{
    HistoricalStandbyAdjustment, HistoricalStandbySelection, HistoricalStandbyState as State,
    HistoricalStandbyTemporary,
};
use crate::update::legacy_completion::{FailedStandbyCut, HistoricalGcCandidate};
use std::collections::{BTreeMap, BTreeSet};

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

fn incomplete_stage(fixture: &Bootstrap, leaf: &str) -> PathBuf {
    let path = fixture.layout.runtime_dir(leaf);
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(path.join("bin")).unwrap();
    fs::set_permissions(path.join("bin"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(path.join("bin/svode"), b"interrupted copy").unwrap();
    fs::set_permissions(path.join("bin/svode"), fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn runtime_ids(runtimes: &[&Runtime]) -> BTreeSet<String> {
    runtimes
        .iter()
        .map(|r| runtime_id(r).unwrap().to_owned())
        .collect()
}

fn assert_inventory(
    fixture: &Bootstrap,
    retained: &[&Runtime],
    complete: &[&Runtime],
    stages: &[&str],
) {
    let before = installation_fingerprint(fixture);
    let unchanged = UnchangedSelection::observe(fixture);
    let physical = runtime_fingerprints(fixture);
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    // A real existing shared runtime lease remains in place. Inventory
    // cannot acquire an idle lease, upgrade it, or interrupt live work.
    root.lock_shared().unwrap();
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    let gc = read.prepare_gc_inventory(&fixture.layout).unwrap();
    assert_eq!(gc.retained_runtime_ids(), &runtime_ids(retained));
    let expected: BTreeMap<_, _> = complete
        .iter()
        .map(|r| (runtime_id(r).unwrap(), *r))
        .collect();
    let mut seen_complete = BTreeSet::new();
    let mut seen_stage = BTreeSet::new();
    for candidate in gc.candidates() {
        match candidate {
            HistoricalGcCandidate::Complete {
                id,
                runtime,
                physical_sha256,
            } => {
                let original = expected[id.as_str()];
                assert!(seen_complete.insert(id.as_str()));
                assert_eq!(runtime_id(runtime).unwrap(), id);
                assert_eq!(runtime.dir, original.dir);
                assert_eq!(runtime.record, original.record);
                assert_eq!(runtime.image_sha256, original.image_sha256);
                assert_eq!(
                    runtime.record.legacy_lineage_sha256.as_deref(),
                    Some(read.lineage())
                );
                assert_eq!(physical_sha256, &physical[&runtime.dir]);
            }
            HistoricalGcCandidate::IncompleteStage {
                leaf,
                physical_sha256,
            } => {
                assert!(seen_stage.insert(leaf.as_str()));
                let path = fixture.layout.runtime_dir(leaf);
                assert_eq!(physical_sha256, &physical[&path]);
                assert!(!path.join(layout::RECORD).exists());
                assert!(read.incomplete_stages().contains(leaf));
            }
        }
    }
    assert_eq!(seen_complete, expected.keys().copied().collect());
    assert_eq!(seen_stage, stages.iter().copied().collect());
    gc.recheck(&fixture.layout).unwrap();
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    assert_eq!(installation_fingerprint(fixture), before);
    assert_eq!(UnchangedSelection::observe(fixture), unchanged);
}

#[test]
fn historical_gc_inventory_retains_actual_current_standby_and_each_ordinary_pending_ref() {
    if !isolated(
        "historical_gc_inventory_retains_actual_current_standby_and_each_ordinary_pending_ref",
    ) {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let original = fixture.layout.active().unwrap();
    let standby = install_prior_standalone(&fixture, false, "0.0.12");
    let pending_candidate = ordinary_image(
        &fixture,
        RuntimeKind::Desktop,
        "0.0.14",
        b"pending candidate",
    );
    let unreferenced = ordinary_image(
        &fixture,
        RuntimeKind::Standalone,
        "0.0.15",
        b"unreferenced complete",
    );
    let leaf = ".staging-desktop-0.0.16-abc";
    incomplete_stage(&fixture, leaf);
    // Only the actual selectors are referenced without Pending.
    assert_inventory(
        &fixture,
        &[&original, &standby],
        &[&pending_candidate, &unreferenced],
        &[leaf],
    );
    let mut pending = waiting_pending(&pending_candidate, Some(&original), Some(&standby)).unwrap();
    for phase in [
        Phase::Waiting,
        Phase::Retiring,
        Phase::Booting,
        Phase::Failed,
    ] {
        pending.phase = phase;
        pending.error = (phase == Phase::Failed).then(|| "retained failure".into());
        write_ordinary_fixture_pending(&fixture, &pending);
        fixture.layout.activate(&original).unwrap();
        install_fixture_launchers(&fixture, &original);
        assert_inventory(
            &fixture,
            &[&original, &standby, &pending_candidate],
            &[&unreferenced],
            &[leaf],
        );
        // The physical current selector can move before journal removal;
        // every original Pending reference must still be retained.
        install_fixture_launchers(&fixture, &pending_candidate);
        fixture.layout.activate(&pending_candidate).unwrap();
        assert_inventory(
            &fixture,
            &[&original, &standby, &pending_candidate],
            &[&unreferenced],
            &[leaf],
        );
    }
    // Fixture completes the ordinary transition: the historical receipt
    // must not make the original package/runtime a perpetual GC reference.
    fs::remove_file(fixture.journal()).unwrap();
    fs::remove_dir_all(&fixture.bin).unwrap();
    assert_inventory(
        &fixture,
        &[&pending_candidate, &standby],
        &[&original, &unreferenced],
        &[leaf],
    );
}

fn persist_adjustment(
    fixture: &Bootstrap,
    root: &File,
    failed: &Pending,
    mut adjustment: HistoricalStandbyAdjustment,
) {
    adjustment.digest = adjustment.calculate_digest(failed).unwrap();
    let mut pending = failed.clone();
    pending.historical_standby_adjustment = Some(Box::new(adjustment));
    fixture
        .layout
        .write_pending_journal_at(root, &PendingJournal::Ordinary(pending))
        .unwrap();
}

fn assert_adjustment_fenced(
    fixture: &Bootstrap,
    transaction: &File,
    root: &File,
    cut: FailedStandbyCut,
    effective: &Runtime,
    retained: &[&Runtime],
) {
    let before = installation_fingerprint(fixture);
    let unchanged = UnchangedSelection::observe(fixture);
    let read = fixture
        .layout
        .prepare_historical_ordinary(transaction, root)
        .unwrap();
    assert_eq!(read.failed_standby_cut(), Some(cut));
    assert_eq!(
        read.effective_pending_standby(),
        Some(runtime_id(effective).unwrap())
    );
    assert_eq!(
        read.retained_pending_runtime_ids()
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>(),
        runtime_ids(retained)
    );
    assert!(read.prepare_gc_inventory(&fixture.layout).is_err());
    assert_eq!(installation_fingerprint(fixture), before);
    assert_eq!(UnchangedSelection::observe(fixture), unchanged);
}

#[test]
fn historical_gc_inventory_retains_failed_original_and_stable_effective_refs_refuses_unresolved() {
    if !isolated(
        "historical_gc_inventory_retains_failed_original_and_stable_effective_refs_refuses_unresolved",
    ) {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let old = install_prior_standalone(&fixture, false, "0.0.13");
    let (current, failed_candidate, failed) = pending_fixture(&fixture, Phase::Failed, "0.0.15");
    let mid = ordinary_image(
        &fixture,
        RuntimeKind::Standalone,
        "0.0.14",
        b"first effective standby",
    );
    let next = ordinary_image(
        &fixture,
        RuntimeKind::Standalone,
        "0.0.16",
        b"second effective standby",
    );
    let unrelated = ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.17", b"not referenced");
    let leaf = ".staging-standalone-0.0.18-def";
    incomplete_stage(&fixture, leaf);
    assert_inventory(
        &fixture,
        &[&current, &old, &failed_candidate],
        &[&mid, &next, &unrelated],
        &[leaf],
    );
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let standby_path = fixture.layout.root().join(layout::STANDALONE);
    let receipt = snapshot(&completed(&fixture));
    let retired = crate::legacy_retirement::historical_tree_fingerprint(
        &fixture.layout.root().join(".legacy-retired"),
    )
    .unwrap();
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    let mut adjust = read
        .fixture_failed_standby_intent(&fixture.layout, &mid)
        .unwrap();
    persist_adjustment(&fixture, &root, &failed, adjust.clone());
    let refs = [&current, &old, &failed_candidate, &mid];
    assert_adjustment_fenced(
        &fixture,
        &transaction,
        &root,
        FailedStandbyCut::Intent,
        &old,
        &refs,
    );
    let State::Intent { from, to } = adjust.state.clone() else {
        unreachable!()
    };
    let stage_name = ".standalone.abc";
    let stage = fixture.layout.root().join(stage_name);
    symlink(Path::new(layout::RUNTIMES).join(&to.id), &stage).unwrap();
    adjust.state = State::Staged {
        from: from.clone(),
        to: to.clone(),
        temporary: HistoricalStandbyTemporary {
            name: stage_name.into(),
            selector: identity(&stage),
        },
    };
    persist_adjustment(&fixture, &root, &failed, adjust.clone());
    assert_adjustment_fenced(
        &fixture,
        &transaction,
        &root,
        FailedStandbyCut::Staged,
        &old,
        &refs,
    );
    fs::remove_file(&stage).unwrap();
    assert_adjustment_fenced(
        &fixture,
        &transaction,
        &root,
        FailedStandbyCut::StagedAbsent,
        &old,
        &refs,
    );
    symlink(Path::new(layout::RUNTIMES).join(&to.id), &stage).unwrap();
    adjust.state = State::Staged {
        from,
        to: to.clone(),
        temporary: HistoricalStandbyTemporary {
            name: stage_name.into(),
            selector: identity(&stage),
        },
    };
    persist_adjustment(&fixture, &root, &failed, adjust.clone());
    fs::rename(&stage, &standby_path).unwrap();
    assert_adjustment_fenced(
        &fixture,
        &transaction,
        &root,
        FailedStandbyCut::Renamed,
        &mid,
        &refs,
    );
    adjust.state = State::Stable {
        selected: HistoricalStandbySelection {
            runtime: to,
            selector: identity(&standby_path),
        },
    };
    persist_adjustment(&fixture, &root, &failed, adjust);
    drop((transaction, root));
    assert_inventory(&fixture, &refs, &[&next, &unrelated], &[leaf]);

    // A later exact adjustment must retain the superseded effective `from`
    // until Stable; then it is genuinely unreferenced. The *original*
    // failed candidate and standby survive every adjustment.
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    let stale = read.prepare_gc_inventory(&fixture.layout).unwrap();
    let mut adjust = read
        .fixture_failed_standby_intent(&fixture.layout, &next)
        .unwrap();
    persist_adjustment(&fixture, &root, &failed, adjust.clone());
    assert!(stale.recheck(&fixture.layout).is_err());
    let refs = [&current, &old, &failed_candidate, &mid, &next];
    assert_adjustment_fenced(
        &fixture,
        &transaction,
        &root,
        FailedStandbyCut::Intent,
        &mid,
        &refs,
    );
    let State::Intent { from, to } = adjust.state.clone() else {
        unreachable!()
    };
    symlink(Path::new(layout::RUNTIMES).join(&to.id), &stage).unwrap();
    adjust.state = State::Staged {
        from,
        to: to.clone(),
        temporary: HistoricalStandbyTemporary {
            name: stage_name.into(),
            selector: identity(&stage),
        },
    };
    persist_adjustment(&fixture, &root, &failed, adjust.clone());
    assert_adjustment_fenced(
        &fixture,
        &transaction,
        &root,
        FailedStandbyCut::Staged,
        &mid,
        &refs,
    );
    fs::rename(&stage, &standby_path).unwrap();
    assert_adjustment_fenced(
        &fixture,
        &transaction,
        &root,
        FailedStandbyCut::Renamed,
        &next,
        &refs,
    );
    adjust.state = State::Stable {
        selected: HistoricalStandbySelection {
            runtime: to,
            selector: identity(&standby_path),
        },
    };
    persist_adjustment(&fixture, &root, &failed, adjust);
    drop((transaction, root));
    assert_inventory(
        &fixture,
        &[&current, &old, &failed_candidate, &next],
        &[&mid, &unrelated],
        &[leaf],
    );
    assert_eq!(snapshot(&completed(&fixture)), receipt);
    assert_eq!(
        crate::legacy_retirement::historical_tree_fingerprint(
            &fixture.layout.root().join(".legacy-retired")
        )
        .unwrap(),
        retired
    );
}

#[test]
fn historical_gc_inventory_refuses_complete_stage_and_unknown_or_missing_references() {
    if !isolated("historical_gc_inventory_refuses_complete_stage_and_unknown_or_missing_references")
    {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let receipt = snapshot(&completed(&fixture));
    let retired = crate::legacy_retirement::historical_tree_fingerprint(
        &fixture.layout.root().join(".legacy-retired"),
    )
    .unwrap();
    let (current, pending_candidate, _) = pending_fixture(&fixture, Phase::Waiting, "0.0.13");
    let complete = ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.14", b"complete stage");
    let leaf = ".staging-desktop-0.0.15-abc";
    let partial = incomplete_stage(&fixture, leaf);
    assert_inventory(
        &fixture,
        &[&current, &pending_candidate],
        &[&complete],
        &[leaf],
    );
    let complete_stage = fixture
        .layout
        .runtime_dir(&format!(".staging-{}", runtime_id(&complete).unwrap()));
    fs::rename(&complete.dir, &complete_stage).unwrap();
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let before = installation_fingerprint(&fixture);
    let unchanged = UnchangedSelection::observe(&fixture);
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    assert_eq!(read.incomplete_stages(), &BTreeSet::from([leaf.to_owned()]));
    assert!(read.prepare_gc_inventory(&fixture.layout).is_err());
    assert_eq!(installation_fingerprint(&fixture), before);
    assert_eq!(UnchangedSelection::observe(&fixture), unchanged);
    fs::rename(&complete_stage, &complete.dir).unwrap();
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    let gc = read.prepare_gc_inventory(&fixture.layout).unwrap();
    // A present malformed record is not genuine absence.
    let malformed = partial.join(layout::RECORD);
    fs::write(&malformed, b"unreadable record shape").unwrap();
    fs::set_permissions(&malformed, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .is_err()
    );
    assert!(gc.recheck(&fixture.layout).is_err());
    assert_eq!(fs::read(&malformed).unwrap(), b"unreadable record shape");
    fs::remove_file(&malformed).unwrap();
    // A foreign direct entry cannot be omitted from a "clean" inventory.
    let foreign = fixture.layout.runtime_dir("unknown-runtime");
    fs::create_dir(&foreign).unwrap();
    fs::set_permissions(&foreign, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .is_err()
    );
    assert!(foreign.is_dir());
    fs::remove_dir(&foreign).unwrap();
    assert!(
        fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .prepare_gc_inventory(&fixture.layout)
            .is_ok()
    );
    // A missing referenced final generation is not proof that there is
    // nothing left to retain. No inventory at all in this cut.
    let outside = tempfile::tempdir().unwrap();
    let missing = outside.path().join("missing-referenced-runtime");
    fs::rename(&pending_candidate.dir, &missing).unwrap();
    assert!(
        fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .is_err()
    );
    assert!(missing.is_dir());
    assert!(partial.is_dir());
    assert_eq!(snapshot(&completed(&fixture)), receipt);
    assert_eq!(
        crate::legacy_retirement::historical_tree_fingerprint(
            &fixture.layout.root().join(".legacy-retired")
        )
        .unwrap(),
        retired
    );
}

#[test]
fn historical_gc_inventory_exact_readback_refuses_replaced_tree_and_wrong_descriptors() {
    if !isolated(
        "historical_gc_inventory_exact_readback_refuses_replaced_tree_and_wrong_descriptors",
    ) {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let current = fixture.layout.active().unwrap();
    let unused = ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.13", b"unused complete");
    let leaf = ".staging-desktop-0.0.14-abc";
    let stage = incomplete_stage(&fixture, leaf);
    let receipt = snapshot(&completed(&fixture));
    let retired = crate::legacy_retirement::historical_tree_fingerprint(
        &fixture.layout.root().join(".legacy-retired"),
    )
    .unwrap();
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let foreign = tempfile::tempdir().unwrap();
    let wrong = File::open(foreign.path()).unwrap();
    assert!(
        fixture
            .layout
            .prepare_historical_ordinary(&wrong, &root)
            .is_err()
    );
    assert!(
        fixture
            .layout
            .prepare_historical_ordinary(&transaction, &wrong)
            .is_err()
    );
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    let inventory = read.prepare_gc_inventory(&fixture.layout).unwrap();
    let physical = identity(&stage);
    fs::rename(&stage, foreign.path().join("original-stage")).unwrap();
    incomplete_stage(&fixture, leaf); // same name and copied bytes, new native directory
    assert_ne!(identity(&stage), physical);
    let fresh = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    assert!(fresh.prepare_gc_inventory(&fixture.layout).is_ok());
    let before = installation_fingerprint(&fixture);
    assert!(inventory.recheck(&fixture.layout).is_err());
    assert!(read.prepare_gc_inventory(&fixture.layout).is_err());
    assert_eq!(installation_fingerprint(&fixture), before);
    drop((transaction, root));
    assert_inventory(&fixture, &[&current], &[&unused], &[leaf]);
    assert_eq!(snapshot(&completed(&fixture)), receipt);
    assert_eq!(
        crate::legacy_retirement::historical_tree_fingerprint(
            &fixture.layout.root().join(".legacy-retired")
        )
        .unwrap(),
        retired
    );
}
