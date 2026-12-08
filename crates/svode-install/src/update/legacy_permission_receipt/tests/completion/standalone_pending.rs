//! Active historical Standalone archive -> shared ordinary Waiting writer
//! -> the same native idle publisher. Never serves a runtime or runs GC.

use super::standalone_author::{UnchangedSelection, archive_source, install_prior_standalone};
use super::*;

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

fn assert_standalone_published(fixture: &Bootstrap, candidate: &Runtime) {
    assert_eq!(fixture.layout.active().unwrap().dir, candidate.dir);
    assert_eq!(fixture.layout.standalone().unwrap().dir, candidate.dir);
    candidate.verify_image().unwrap();
    for name in crate::LAUNCHERS {
        assert_eq!(
            fs::read(fixture.layout.launcher(name)).unwrap(),
            fs::read(candidate.binary(LAUNCHER_BINARY)).unwrap()
        );
    }
    assert!(!fixture.journal().exists());
    assert_prepared_ordinary(fixture, candidate, Some(candidate), None);
    assert_denied(fixture);
}

fn retirement(fixture: &Bootstrap) -> String {
    crate::legacy_retirement::historical_tree_fingerprint(
        &fixture.layout.root().join(".legacy-retired"),
    )
    .unwrap()
}

#[test]
fn historical_standalone_waiting_actual_archive_idle_and_busy_owner() {
    if !isolated("historical_standalone_waiting_actual_archive_idle_and_busy_owner") {
        return;
    }
    for busy in [false, true] {
        let fixture = historical_ordinary_fixture();
        let previous = install_prior_standalone(&fixture, true, "0.0.13");
        let probe = desktop_publication_source(&fixture, true);
        let archive = archive_source(&fixture);
        let receipt = snapshot(&completed(&fixture));
        let retired = retirement(&fixture);
        let live = busy.then(|| {
            let root = File::open(fixture.layout.root()).unwrap();
            root.lock_shared().unwrap();
            root
        });
        let (candidate, runtimes, expected, pending_file) = {
            let transaction = fixture.layout.installation_lock().unwrap();
            let root = File::open(fixture.layout.root()).unwrap();
            let authored = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &root)
                .unwrap()
                .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
                .unwrap();
            let candidate = authored.authored().unwrap().clone();
            let expected = waiting_pending(&candidate, Some(&previous), Some(&previous)).unwrap();
            let before = UnchangedSelection::observe(&fixture);
            let runtimes = runtime_fingerprints(&fixture);
            let waiting = authored.author_waiting_pending(&fixture.layout).unwrap();
            assert!(waiting.pending() == Some(&expected));
            assert!(actual_ordinary_pending(&fixture) == expected);
            assert_eq!(mode(&fixture.journal()), 0o600);
            assert_eq!(
                fs::read(fixture.journal()).unwrap(),
                serde_json::to_vec(&PendingJournal::Ordinary(expected.clone())).unwrap()
            );
            before.assert_same_except_journal(&fixture);
            assert_eq!(runtime_fingerprints(&fixture), runtimes);
            assert_eq!(waiting.current().dir, previous.dir);
            assert_eq!(waiting.standalone().unwrap().dir, previous.dir);
            let pending_file = snapshot(&fixture.journal());
            // Consume the actual returned, descriptor-borrowed post-Waiting
            // owner, not a synthetic Pending or fresh caller-selected image.
            assert_eq!(waiting.recover_idle(&fixture.layout).unwrap(), !busy);
            if busy {
                assert_eq!(snapshot(&fixture.journal()), pending_file);
                before.assert_same_except_journal(&fixture);
                assert!(!probe.exists());
                assert!(fixture.layout.try_idle_installation().unwrap().is_none());
            }
            (candidate, runtimes, expected, pending_file)
        };
        if busy {
            assert_eq!(snapshot(&fixture.journal()), pending_file);
            assert!(actual_ordinary_pending(&fixture) == expected);
            drop(live);
            assert!(publish_historical_waiting(&fixture).unwrap());
        }
        assert_standalone_published(&fixture, &candidate);
        assert_eq!(fs::read(&probe).unwrap(), b"x");
        assert_eq!(runtime_fingerprints(&fixture), runtimes); // no GC
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(retirement(&fixture), retired);
    }
}

#[test]
fn historical_standalone_waiting_actual_partial_forward_known_failure_rollback() {
    use crate::update::legacy_completion::PublicationCheckpoint as At;
    if !isolated("historical_standalone_waiting_actual_partial_forward_known_failure_rollback") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let previous = install_prior_standalone(&fixture, true, "0.0.13");
    let probe = desktop_publication_source(&fixture, true);
    // Actual --version probe succeeds before the first native publication,
    // then fails on reentry after the precisely retained standby rename.
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] || exit 91\nif [ -e '{}' ]; then printf x >> '{}'; exit 1; fi\nprintf x >> '{}'\nexit 0\n",
        probe.display(),
        probe.display(),
        probe.display()
    );
    svode_testkit::write_executable(fixture.bin.join(crate::SERVER_BINARY), script).unwrap();
    let archive = archive_source(&fixture);
    let receipt = snapshot(&completed(&fixture));
    let retired = retirement(&fixture);
    let (pending, candidate, runtimes, pending_file) = {
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
            .unwrap();
        let candidate = authored.authored().unwrap().clone();
        let waiting = authored.author_waiting_pending(&fixture.layout).unwrap();
        let pending = waiting.pending().unwrap().clone();
        let pending_file = snapshot(&fixture.journal());
        let runtimes = runtime_fingerprints(&fixture);
        let mut stopped = false;
        let result = waiting.recover_idle_with_interruption(&fixture.layout, |at, path| {
            if at == At::AfterRename && path == fixture.layout.root().join(layout::STANDALONE) {
                stopped = true;
                return Err(interrupted());
            }
            Ok(())
        });
        assert!(result.is_err() && stopped);
        (pending, candidate, runtimes, pending_file)
    };
    assert_eq!(snapshot(&fixture.journal()), pending_file);
    assert_eq!(fixture.layout.active().unwrap().dir, previous.dir);
    assert_eq!(fixture.layout.standalone().unwrap().dir, candidate.dir);
    assert_eq!(fs::read(&probe).unwrap(), b"x");
    let error = publish_historical_waiting(&fixture).unwrap_err();
    assert_eq!(error.code, "INSTALL_RUNTIME_START_FAILED");
    let mut failed = pending;
    failed.fail(&error);
    assert_restored_pending(&fixture, &previous, &failed);
    let failed_file = snapshot(&fixture.journal());
    assert!(!publish_historical_waiting(&fixture).unwrap()); // retain exact ordinary failure
    assert_eq!(snapshot(&fixture.journal()), failed_file);
    assert_eq!(fs::read(&probe).unwrap(), b"xx");
    assert_eq!(runtime_fingerprints(&fixture), runtimes);
    assert_eq!(snapshot(&completed(&fixture)), receipt);
    assert_eq!(retirement(&fixture), retired);
}

#[test]
fn historical_standalone_waiting_replaces_only_owned_recovered_pending() {
    if !isolated("historical_standalone_waiting_replaces_only_owned_recovered_pending") {
        return;
    }
    for phase in [Phase::Waiting, Phase::Failed] {
        let fixture = historical_ordinary_fixture();
        let (previous, _, mut old, probe) = historical_standalone_pending(&fixture, phase, true);
        if phase == Phase::Waiting {
            old.confirmation = Some("prior confirmed selection".into());
            write_ordinary_fixture_pending(&fixture, &old);
        }
        let archive = archive_source(&fixture);
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.15")
            .unwrap();
        let new = waiting_pending(
            authored.authored().unwrap(),
            Some(&previous),
            Some(&previous),
        )
        .unwrap();
        assert_ne!(new.candidate, old.candidate);
        let before = UnchangedSelection::observe(&fixture);
        let slot = snapshot(&fixture.journal());
        let runtimes = runtime_fingerprints(&fixture);
        let waiting = authored.author_waiting_pending(&fixture.layout).unwrap();
        assert!(waiting.pending() == Some(&new));
        assert!(new.confirmation.is_none() && new.error.is_none());
        assert_ne!(snapshot(&fixture.journal()), slot);
        before.assert_same_except_journal(&fixture);
        assert_eq!(runtime_fingerprints(&fixture), runtimes);
        assert!(!probe.exists());
    }
    for change in [
        "selected",
        "standby-swapped",
        "mixed-launchers",
        "incomplete",
    ] {
        let fixture = historical_ordinary_fixture();
        let (previous, candidate, pending, probe) =
            historical_standalone_pending(&fixture, Phase::Waiting, true);
        match change {
            "selected" => select_pending_candidate(&fixture, &candidate),
            "standby-swapped" => {
                install_fixture_launchers(&fixture, &candidate);
                fixture.layout.set_standalone(&candidate).unwrap();
            }
            "mixed-launchers" => {
                fs::copy(
                    candidate.binary(LAUNCHER_BINARY),
                    fixture.layout.launcher("svode"),
                )
                .unwrap();
            }
            "incomplete" => {
                let incomplete = fixture.layout.runtime_dir(".staging-standalone-0.0.14-abc");
                fs::create_dir(&incomplete).unwrap();
                fs::set_permissions(&incomplete, fs::Permissions::from_mode(0o700)).unwrap();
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
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.15")
            .unwrap();
        let before = installation_fingerprint(&fixture);
        assert!(
            authored.author_waiting_pending(&fixture.layout).is_err(),
            "{change}"
        );
        assert_eq!(installation_fingerprint(&fixture), before, "{change}");
        assert!(actual_ordinary_pending(&fixture) == pending);
        if change != "selected" {
            assert_eq!(fixture.layout.active().unwrap().dir, previous.dir);
        }
        assert!(!probe.exists());
    }
}

#[test]
fn historical_standalone_waiting_refuses_inactive_and_noop_routes() {
    if !isolated("historical_standalone_waiting_refuses_inactive_and_noop_routes") {
        return;
    }
    for standby in [false, true] {
        let fixture = historical_ordinary_fixture();
        let archive = archive_source(&fixture);
        if standby {
            install_prior_standalone(&fixture, false, "0.0.13");
        }
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
            .unwrap();
        assert_eq!(authored.authored().is_some(), standby);
        let before = installation_fingerprint(&fixture);
        assert!(
            authored
                .author_waiting_pending_with_interruption(
                    &fixture.layout,
                    |_| panic!("inactive archive cannot write"),
                    || panic!("cannot publish")
                )
                .is_err()
        );
        assert_eq!(installation_fingerprint(&fixture), before);
        assert!(!fixture.journal().exists());
    }
}

#[test]
fn historical_standalone_waiting_rechecks_stale_source_cut_and_old_pending() {
    if !isolated("historical_standalone_waiting_rechecks_stale_source_cut_and_old_pending") {
        return;
    }
    for change in [
        "source",
        "candidate",
        "current",
        "standby",
        "pending",
        "phase",
    ] {
        let fixture = historical_ordinary_fixture();
        let (previous, _, pending, probe) =
            historical_standalone_pending(&fixture, Phase::Waiting, true);
        let archive = archive_source(&fixture);
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.15")
            .unwrap();
        match change {
            "source" => fs::write(
                archive.path().join("bin").join(crate::SERVER_BINARY),
                b"changed source",
            )
            .unwrap(),
            "candidate" => fs::write(
                authored.authored().unwrap().binary(crate::SERVER_BINARY),
                b"changed copied image",
            )
            .unwrap(),
            "current" => fixture.layout.activate(&previous).unwrap(),
            "standby" => fixture.layout.set_standalone(&previous).unwrap(),
            "pending" => fixture
                .layout
                .write_pending_journal_at(&root, &PendingJournal::Ordinary(pending.clone()))
                .unwrap(),
            "phase" => fixture
                .layout
                .write_pending_journal_at(
                    &root,
                    &PendingJournal::Ordinary(Pending {
                        phase: Phase::Retiring,
                        ..pending
                    }),
                )
                .unwrap(),
            _ => unreachable!(),
        }
        let before = installation_fingerprint(&fixture);
        assert!(
            authored
                .author_waiting_pending_with_interruption(
                    &fixture.layout,
                    |_| panic!("stale cut cannot stage"),
                    || panic!("cannot publish")
                )
                .is_err(),
            "{change}"
        );
        assert_eq!(installation_fingerprint(&fixture), before, "{change}");
        assert!(!probe.exists());
    }
}

#[test]
fn historical_standalone_waiting_rechecks_archive_at_actual_rename_boundaries() {
    if !isolated("historical_standalone_waiting_rechecks_archive_at_actual_rename_boundaries") {
        return;
    }
    for after in [false, true] {
        let fixture = historical_ordinary_fixture();
        let (previous, _, _, probe) = historical_standalone_pending(&fixture, Phase::Waiting, true);
        let archive = archive_source(&fixture);
        let receipt = snapshot(&completed(&fixture));
        let retired = retirement(&fixture);
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.15")
            .unwrap();
        let expected = waiting_pending(
            authored.authored().unwrap(),
            Some(&previous),
            Some(&previous),
        )
        .unwrap();
        let prior_slot = snapshot(&fixture.journal());
        let before = UnchangedSelection::observe(&fixture);
        let mut reached_staged = false;
        let mut reached_renamed = false;
        let changed_source = || {
            fs::write(
                archive.path().join("bin").join(crate::SERVER_BINARY),
                b"source changed at journal boundary",
            )
            .unwrap()
        };
        let result = authored.author_waiting_pending_with_interruption(
            &fixture.layout,
            |temporary| {
                assert!(temporary.is_file());
                reached_staged = true;
                assert_eq!(snapshot(&fixture.journal()), prior_slot);
                if !after {
                    changed_source();
                }
            },
            || {
                assert!(after);
                reached_renamed = true;
                assert!(actual_ordinary_pending(&fixture) == expected);
                changed_source();
            },
        );
        assert!(result.is_err());
        assert!(reached_staged);
        assert_eq!(reached_renamed, after);
        if after {
            // The real exact durable Waiting may survive lost readback;
            // there is no fabricated positive handoff or deletion.
            assert!(actual_ordinary_pending(&fixture) == expected);
        } else {
            assert_eq!(snapshot(&fixture.journal()), prior_slot);
        }
        before.assert_same_except_journal(&fixture);
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(retirement(&fixture), retired);
        assert!(!probe.exists());
    }
}
