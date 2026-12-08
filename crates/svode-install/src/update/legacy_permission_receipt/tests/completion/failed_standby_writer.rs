//! Actual same-owner Failed standby adjustment, native interlock and
//! recovery tests. No fixture-created stage is used as writer authority.

use super::failed_standby::assert_cut;
use super::standalone_author::{UnchangedSelection, archive_source, install_prior_standalone};
use super::*;
use crate::host_inspection::HistoricalStandbyState as State;
use crate::update::legacy_completion::{FailedStandbyCheckpoint as At, FailedStandbyCut as Cut};

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

fn actual_fixture() -> (Bootstrap, Runtime, Pending, tempfile::TempDir, PathBuf) {
    let fixture = historical_ordinary_fixture();
    let old = install_prior_standalone(&fixture, false, "0.0.13");
    // Both the failed and new actual images have a --version receipt.
    // Standby mutation must never probe either runtime.
    let probe = desktop_publication_source(&fixture, true);
    let (_, _, failed) = pending_fixture(&fixture, Phase::Failed, "0.0.15");
    let archive = archive_source(&fixture);
    (fixture, old, failed, archive, probe)
}

fn standby_path(fixture: &Bootstrap) -> PathBuf {
    fixture.layout.root().join(layout::STANDALONE)
}

fn assert_original_failed(fixture: &Bootstrap, failed: &Pending) {
    let mut original = actual_ordinary_pending(fixture);
    original.historical_standby_adjustment = None;
    assert!(original == *failed);
}

#[test]
fn historical_failed_standby_writer_actual_double_update_live_and_effective_waiting() {
    if !isolated("historical_failed_standby_writer_actual_double_update_live_and_effective_waiting")
    {
        return;
    }
    let (fixture, old, failed, archive, probe) = actual_fixture();
    let fixed = UnchangedSelection::observe(&fixture);
    let live = File::open(fixture.layout.root()).unwrap();
    live.lock_shared().unwrap();
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    let transaction = fixture.layout.installation_lock().unwrap();
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &live)
        .unwrap();
    let authored = read
        .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
        .unwrap();
    let first = authored.authored().unwrap().clone();
    let runtimes = runtime_fingerprints(&fixture);
    let staged_path = std::cell::RefCell::new(None);
    let mut checkpoints = Vec::new();
    let committed = authored
        .publish_failed_inactive_standby_with_interruption(&fixture.layout, |at, path| {
            checkpoints.push(at);
            assert_original_failed(&fixture, &failed);
            fixed.assert_same_except_standby_and_journal(&fixture);
            assert!(fixture.layout.try_idle_installation().unwrap().is_none());
            match at {
                At::BeforeStageBinding => {
                    assert_eq!(fixture.layout.standalone().unwrap().dir, old.dir);
                    assert_eq!(
                        fs::read_link(path).unwrap(),
                        Path::new(layout::RUNTIMES).join(runtime_id(&first).unwrap())
                    );
                    *staged_path.borrow_mut() = Some((path.to_path_buf(), identity(path)));
                }
                At::BeforeSelectorRename => {
                    let pending = actual_ordinary_pending(&fixture);
                    let state = &pending
                        .historical_standby_adjustment
                        .as_ref()
                        .unwrap()
                        .state;
                    let State::Staged { temporary, .. } = state else {
                        panic!("bound durable Staged before rename")
                    };
                    assert_eq!(temporary.name, path.file_name().unwrap().to_str().unwrap());
                    assert_eq!(temporary.selector, identity(path));
                    assert_eq!(fixture.layout.standalone().unwrap().dir, old.dir);
                    assert_eq!(staged_path.borrow().as_ref().unwrap().1, identity(path));
                }
                At::AfterSelectorRename => {
                    let staged = staged_path.borrow();
                    let (temporary, before) = staged.as_ref().unwrap();
                    assert!(fs::symlink_metadata(temporary).is_err());
                    assert!(layout::same_renamed_leaf(before, &identity(path)));
                    assert_eq!(fixture.layout.standalone().unwrap().dir, first.dir);
                }
                _ => {}
            }
            Ok(())
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        checkpoints,
        [
            At::BeforeIntentWrite,
            At::BeforeIntentRename,
            At::AfterIntentRename,
            At::BeforeStage,
            At::BeforeStageBinding,
            At::BeforeBindingWrite,
            At::BeforeBindingRename,
            At::AfterBindingRename,
            At::BeforeSelectorRename,
            At::AfterSelectorRename,
            At::BeforeStableWrite,
            At::BeforeStableRename,
            At::AfterStableRename
        ]
    );
    assert_eq!(committed.failed_standby_cut(), Some(Cut::Stable));
    assert_eq!(committed.standalone().unwrap().dir, first.dir);
    assert_eq!(runtime_fingerprints(&fixture), runtimes);
    fixed.assert_same_except_standby_and_journal(&fixture);
    let first_id = runtime_id(&first).unwrap();
    assert_cut(
        &fixture,
        &transaction,
        &live,
        &failed,
        Cut::Stable,
        first_id,
        &[first_id],
    );
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &live)
        .unwrap();
    let authored = read
        .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.16")
        .unwrap();
    let second = authored.authored().unwrap().clone();
    let runtimes = runtime_fingerprints(&fixture);
    let second_id = runtime_id(&second).unwrap();
    let committed = authored
        .publish_failed_inactive_standby(&fixture.layout)
        .unwrap()
        .unwrap();
    assert_eq!(committed.failed_standby_cut(), Some(Cut::Stable));
    assert_eq!(committed.effective_pending_standby(), Some(second_id));
    assert!(!committed.retained_pending_runtime_ids().contains(first_id));
    assert!(
        committed
            .retained_pending_runtime_ids()
            .contains(runtime_id(&old).unwrap())
    );
    fixed.assert_same_except_standby_and_journal(&fixture);
    assert_eq!(runtime_fingerprints(&fixture), runtimes); // no GC
    assert_original_failed(&fixture, &failed);
    let failed_slot = snapshot(&fixture.journal());
    assert!(!committed.recover_idle(&fixture.layout).unwrap());
    assert_eq!(snapshot(&fixture.journal()), failed_slot);
    assert_eq!(fixture.layout.standalone().unwrap().dir, second.dir);

    // The ordinary new Desktop candidate may supersede this exact stable
    // Failed, but its fresh Waiting must retain the current effective
    // standby, not the failed operation's original old reference.
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &live)
        .unwrap();
    let desktop = DesktopRuntime {
        version: "0.0.17",
        ..fixture.desktop()
    };
    let authored = read
        .author_desktop_candidate(&fixture.layout, &desktop)
        .unwrap();
    let new_id = runtime_id(authored.authored().unwrap()).unwrap().to_owned();
    let waiting = authored
        .author_waiting_pending(&fixture.layout)
        .unwrap()
        .unwrap();
    let pending = waiting.pending().unwrap();
    assert_eq!(pending.candidate, new_id);
    assert_eq!(pending.standalone.as_deref(), Some(second_id));
    assert!(
        pending.phase == Phase::Waiting
            && pending.error.is_none()
            && pending.historical_standby_adjustment.is_none()
    );
    assert!(!waiting.recover_idle(&fixture.layout).unwrap()); // actual live SH still fences rollout
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    assert!(!probe.exists());
    fixed.assert_same_except_standby_and_journal(&fixture);
    assert!(fixture.layout.guard_ordinary_pending().is_err());
}

fn exercise_interruption(stop: At, expected: Option<Cut>, new_selected: bool) {
    let (fixture, old, failed, archive, probe) = actual_fixture();
    let fixed = UnchangedSelection::observe(&fixture);
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let old_selector = identity(&standby_path(&fixture));
    let old_journal = snapshot(&fixture.journal());
    let authored = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap()
        .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
        .unwrap();
    let candidate = authored.authored().unwrap().clone();
    let runtimes = runtime_fingerprints(&fixture);
    let mut hit = false;
    let result =
        authored.publish_failed_inactive_standby_with_interruption(&fixture.layout, |at, _| {
            if at == stop {
                hit = true;
                return Err(interrupted());
            }
            Ok(())
        });
    assert!(hit && result.is_err(), "{stop:?}");
    assert_original_failed(&fixture, &failed);
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    assert_eq!(read.failed_standby_cut(), expected, "{stop:?}");
    let old_id = runtime_id(&old).unwrap();
    let new_id = runtime_id(&candidate).unwrap();
    if expected.is_none() {
        assert_eq!(snapshot(&fixture.journal()), old_journal);
        assert_eq!(identity(&standby_path(&fixture)), old_selector);
        assert!(
            read.recover_failed_standby_adjustment(&fixture.layout)
                .is_err()
        );
    } else {
        let bound_stage = match &read
            .pending()
            .unwrap()
            .historical_standby_adjustment
            .as_ref()
            .unwrap()
            .state
        {
            State::Staged { temporary, .. } if expected == Some(Cut::Staged) => {
                Some(temporary.clone())
            }
            _ => None,
        };
        let before_selector = identity(&standby_path(&fixture));
        assert_eq!(
            read.standalone().unwrap().dir,
            if matches!(expected, Some(Cut::Renamed | Cut::Stable)) {
                candidate.dir.clone()
            } else {
                old.dir.clone()
            }
        );
        let before_journal = snapshot(&fixture.journal());
        drop(archive); // only exact immutable copied target/recorded stage is needed for recovery
        let mut callbacks = Vec::new();
        let committed = read
            .recover_failed_standby_adjustment_with_interruption(&fixture.layout, |at, path| {
                callbacks.push(at);
                if at == At::BeforeSelectorRename {
                    let stage = bound_stage.as_ref().unwrap();
                    assert_eq!(path.file_name().unwrap(), stage.name.as_str());
                    assert_eq!(identity(path), stage.selector);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(committed.failed_standby_cut(), Some(Cut::Stable));
        assert_eq!(
            committed.effective_pending_standby(),
            Some(if new_selected { new_id } else { old_id })
        );
        let final_selector = identity(&standby_path(&fixture));
        if let Some(stage) = bound_stage {
            assert!(layout::same_renamed_leaf(&stage.selector, &final_selector));
            assert_eq!(
                callbacks,
                [
                    At::BeforeSelectorRename,
                    At::AfterSelectorRename,
                    At::BeforeStableWrite,
                    At::BeforeStableRename,
                    At::AfterStableRename
                ]
            );
        } else {
            assert_eq!(final_selector, before_selector); // no selector replay on abort/already renamed
            if expected == Some(Cut::Stable) {
                assert!(callbacks.is_empty());
                assert_eq!(snapshot(&fixture.journal()), before_journal);
            } else {
                assert_eq!(
                    callbacks,
                    [
                        At::BeforeStableWrite,
                        At::BeforeStableRename,
                        At::AfterStableRename
                    ]
                );
            }
        }
        let selected_ref = [new_id];
        let extras = if new_selected { &selected_ref[..] } else { &[] };
        assert_cut(
            &fixture,
            &transaction,
            &root,
            &failed,
            Cut::Stable,
            if new_selected { new_id } else { old_id },
            extras,
        );
    }
    assert_original_failed(&fixture, &failed);
    fixed.assert_same_except_standby_and_journal(&fixture);
    assert_eq!(runtime_fingerprints(&fixture), runtimes);
    assert!(!probe.exists());
}

#[test]
fn historical_failed_standby_writer_actual_intent_and_stage_binding_interruptions_abort_exact_old()
{
    if !isolated(
        "historical_failed_standby_writer_actual_intent_and_stage_binding_interruptions_abort_exact_old",
    ) {
        return;
    }
    for (stop, cut) in [
        (At::BeforeIntentWrite, None),
        (At::BeforeIntentRename, None),
        (At::AfterIntentRename, Some(Cut::Intent)),
        (At::BeforeStage, Some(Cut::Intent)),
        (At::BeforeStageBinding, Some(Cut::Intent)),
        (At::BeforeBindingWrite, Some(Cut::Intent)),
        (At::BeforeBindingRename, Some(Cut::Intent)),
        (At::AfterBindingRename, Some(Cut::StagedAbsent)),
    ] {
        exercise_interruption(stop, cut, false);
    }
}

#[test]
fn historical_failed_standby_writer_actual_retained_stage_and_postrename_recovery_exact_once() {
    if !isolated(
        "historical_failed_standby_writer_actual_retained_stage_and_postrename_recovery_exact_once",
    ) {
        return;
    }
    for (stop, cut) in [
        (At::BeforeSelectorRename, Cut::Staged),
        (At::AfterSelectorRename, Cut::Renamed),
        (At::BeforeStableWrite, Cut::Renamed),
        (At::BeforeStableRename, Cut::Renamed),
        (At::AfterStableRename, Cut::Stable),
    ] {
        exercise_interruption(stop, Some(cut), true);
    }
}

#[test]
fn historical_failed_standby_writer_unknown_replaced_actual_stage_journal_and_selector_refuse() {
    if !isolated(
        "historical_failed_standby_writer_unknown_replaced_actual_stage_journal_and_selector_refuse",
    ) {
        return;
    }
    for stop in [
        At::BeforeStageBinding,
        At::BeforeBindingRename,
        At::BeforeSelectorRename,
        At::AfterSelectorRename,
        At::BeforeStableRename,
    ] {
        let (fixture, _, failed, archive, probe) = actual_fixture();
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
            .unwrap();
        let candidate = authored.authored().unwrap().clone();
        let runtimes = runtime_fingerprints(&fixture);
        let receipt = snapshot(&completed(&fixture));
        let mut unknown = None;
        let result = authored.publish_failed_inactive_standby_with_interruption(
            &fixture.layout,
            |at, path| {
                if at != stop {
                    return Ok(());
                }
                let changed = match stop {
                    At::BeforeStageBinding | At::BeforeSelectorRename => {
                        let target = fs::read_link(path).unwrap();
                        fs::remove_file(path).unwrap();
                        symlink(target, path).unwrap();
                        path.to_path_buf()
                    }
                    At::BeforeBindingRename => {
                        let bytes = fs::read(path).unwrap();
                        fs::remove_file(path).unwrap();
                        fs::write(path, bytes).unwrap();
                        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
                        path.to_path_buf()
                    }
                    At::AfterSelectorRename => {
                        fixture.layout.set_standalone(&candidate).unwrap();
                        standby_path(&fixture)
                    }
                    At::BeforeStableRename => {
                        fixture
                            .layout
                            .activate(&fixture.layout.active().unwrap())
                            .unwrap();
                        fixture.layout.root().join(layout::CURRENT)
                    }
                    _ => unreachable!(),
                };
                unknown = Some((changed.clone(), identity(&changed)));
                Ok(())
            },
        );
        assert!(result.is_err(), "{stop:?}");
        let (path, exact) = unknown.expect("actual interruption mutation");
        assert_eq!(identity(&path), exact); // never remove/revert unknown leaf
        assert_original_failed(&fixture, &failed);
        let before = installation_fingerprint(&fixture);
        assert!(
            fixture
                .layout
                .prepare_historical_ordinary(&transaction, &root)
                .is_err(),
            "{stop:?}"
        );
        assert_eq!(installation_fingerprint(&fixture), before);
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(runtime_fingerprints(&fixture), runtimes);
        assert!(!probe.exists());
    }
}

#[test]
fn historical_failed_standby_writer_actual_source_changes_and_staged_recovery_refusal() {
    if !isolated(
        "historical_failed_standby_writer_actual_source_changes_and_staged_recovery_refusal",
    ) {
        return;
    }
    for stop in [At::BeforeBindingRename, At::AfterSelectorRename] {
        let (fixture, old, failed, archive, probe) = actual_fixture();
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
            .unwrap();
        let candidate = authored.authored().unwrap().clone();
        let mut changed = false;
        let result =
            authored.publish_failed_inactive_standby_with_interruption(&fixture.layout, |at, _| {
                if at == stop {
                    changed = true;
                    fs::write(
                        archive.path().join("bin").join(crate::SERVER_BINARY),
                        b"changed original archive source",
                    )
                    .unwrap();
                }
                Ok(())
            });
        assert!(result.is_err() && changed);
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        assert_eq!(
            read.failed_standby_cut(),
            Some(if stop == At::BeforeBindingRename {
                Cut::Intent
            } else {
                Cut::Renamed
            })
        );
        drop(archive);
        let committed = read
            .recover_failed_standby_adjustment(&fixture.layout)
            .unwrap();
        assert_eq!(
            committed.standalone().unwrap().dir,
            if stop == At::BeforeBindingRename {
                old.dir
            } else {
                candidate.dir
            }
        );
        assert_original_failed(&fixture, &failed);
        assert!(!probe.exists());
    }

    // The already durable retained private leaf is not a newly-created
    // cleanup target of a recovery refusal. A fresh exact retry consumes
    // the same recorded native inode, not a recreated symlink.
    let (fixture, _, failed, archive, probe) = actual_fixture();
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let authored = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap()
        .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
        .unwrap();
    let candidate = authored.authored().unwrap().clone();
    assert!(
        authored
            .publish_failed_inactive_standby_with_interruption(&fixture.layout, |at, _| {
                if at == At::BeforeSelectorRename {
                    Err(interrupted())
                } else {
                    Ok(())
                }
            })
            .is_err()
    );
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    assert_eq!(read.failed_standby_cut(), Some(Cut::Staged));
    let pending = read.pending().unwrap();
    let State::Staged { temporary, .. } = &pending
        .historical_standby_adjustment
        .as_ref()
        .unwrap()
        .state
    else {
        unreachable!()
    };
    let path = fixture.layout.root().join(&temporary.name);
    let recorded = temporary.selector.clone();
    let before = installation_fingerprint(&fixture);
    assert!(
        read.recover_failed_standby_adjustment_with_interruption(&fixture.layout, |at, _| {
            if at == At::BeforeSelectorRename {
                Err(interrupted())
            } else {
                Ok(())
            }
        })
        .is_err()
    );
    assert_eq!(identity(&path), recorded);
    assert_eq!(installation_fingerprint(&fixture), before);
    drop(archive);
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    let committed = read
        .recover_failed_standby_adjustment(&fixture.layout)
        .unwrap();
    assert_eq!(committed.standalone().unwrap().dir, candidate.dir);
    assert!(layout::same_renamed_leaf(
        &recorded,
        &identity(&standby_path(&fixture))
    ));
    assert_original_failed(&fixture, &failed);
    assert!(!probe.exists());
}

#[test]
fn historical_failed_standby_writer_refuses_wrong_route_or_unrecovered_failure_and_keeps_noop() {
    if !isolated(
        "historical_failed_standby_writer_refuses_wrong_route_or_unrecovered_failure_and_keeps_noop",
    ) {
        return;
    }
    for case in [
        "no-pending",
        "active",
        "mixed",
        "selected-failed",
        "stale",
        "no-standby",
    ] {
        let fixture = historical_ordinary_fixture();
        match case {
            "no-pending" => {
                install_prior_standalone(&fixture, false, "0.0.13");
            }
            "active" => {
                historical_standalone_pending(&fixture, Phase::Failed, true);
            }
            "mixed" | "selected-failed" | "stale" => {
                install_prior_standalone(&fixture, false, "0.0.13");
                let (_, candidate, _) = pending_fixture(&fixture, Phase::Failed, "0.0.15");
                if case == "mixed" {
                    fs::copy(
                        candidate.binary(LAUNCHER_BINARY),
                        fixture.layout.launcher("svode"),
                    )
                    .unwrap();
                } else if case == "selected-failed" {
                    select_pending_candidate(&fixture, &candidate);
                }
            }
            "no-standby" => {
                pending_fixture(&fixture, Phase::Failed, "0.0.15");
            }
            _ => unreachable!(),
        }
        let archive = archive_source(&fixture);
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.16")
            .unwrap();
        if case == "stale" {
            fixture
                .layout
                .activate(&fixture.layout.active().unwrap())
                .unwrap();
        }
        let before = installation_fingerprint(&fixture);
        let result = authored
            .publish_failed_inactive_standby_with_interruption(&fixture.layout, |_, _| {
                panic!("wrong route must not write")
            });
        if case == "no-standby" {
            assert!(result.unwrap().is_none());
        } else {
            assert!(result.is_err(), "{case}");
        }
        assert_eq!(installation_fingerprint(&fixture), before);
    }
}
