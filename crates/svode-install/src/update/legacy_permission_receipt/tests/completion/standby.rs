//! Actual no-Pending inactive Standalone selector publication, under the
//! live Desktop historical transaction and same native stable-leaf writer.

use super::standalone_author::{UnchangedSelection, archive_source, install_prior_standalone};
use super::*;
use crate::update::legacy_completion::PublicationCheckpoint as At;

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

fn standby_path(fixture: &Bootstrap) -> PathBuf {
    fixture.layout.root().join(layout::STANDALONE)
}

#[test]
fn historical_inactive_standby_actual_one_selector_rename_with_live_desktop() {
    if !isolated("historical_inactive_standby_actual_one_selector_rename_with_live_desktop") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let desktop = fixture.layout.active().unwrap();
    let old = install_prior_standalone(&fixture, false, "0.0.13");
    let probe = desktop_publication_source(&fixture, true);
    let archive = archive_source(&fixture);
    let live = File::open(fixture.layout.root()).unwrap();
    live.lock_shared().unwrap();
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    let candidate = {
        let transaction = fixture.layout.installation_lock().unwrap();
        // The actual retained SH file itself is the root of both author
        // and standby update; no idle lock, no release/retirement.
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &live)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
            .unwrap();
        let candidate = authored.authored().unwrap().clone();
        let before = UnchangedSelection::observe(&fixture);
        let runtimes = runtime_fingerprints(&fixture);
        let old_selector = identity(&standby_path(&fixture));
        let mut steps = [0; 3];
        let mut staged = None;
        let selected = authored
            .publish_inactive_standby_with_interruption(&fixture.layout, |at, path| {
                match at {
                    At::BeforeStage => {
                        steps[0] += 1;
                        assert_eq!(path, standby_path(&fixture));
                        assert_eq!(identity(path), old_selector);
                    }
                    At::BeforeRename => {
                        steps[1] += 1;
                        assert_eq!(path.parent(), Some(fixture.layout.root()));
                        assert_eq!(
                            fs::read_link(path).unwrap(),
                            Path::new(layout::RUNTIMES).join(runtime_id(&candidate).unwrap())
                        );
                        staged = Some(identity(path));
                        assert_eq!(identity(&standby_path(&fixture)), old_selector);
                    }
                    At::AfterRename => {
                        steps[2] += 1;
                        assert_eq!(path, standby_path(&fixture));
                        assert!(layout::same_renamed_leaf(
                            staged.as_ref().unwrap(),
                            &identity(path)
                        ));
                    }
                    _ => panic!("inactive standby cannot write another leaf or Pending"),
                }
                assert!(fixture.layout.try_idle_installation().unwrap().is_none());
                assert_eq!(fixture.layout.active().unwrap().dir, desktop.dir);
                assert!(!fixture.journal().exists());
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(steps, [1, 1, 1]);
        assert_eq!(selected.current().dir, desktop.dir);
        assert_eq!(selected.standalone().unwrap().dir, candidate.dir);
        assert!(selected.pending().is_none());
        assert!(selected.runtime(runtime_id(&old).unwrap()).is_some());
        before.assert_same_except_standby(&fixture);
        assert_ne!(identity(&standby_path(&fixture)), old_selector);
        assert_eq!(runtime_fingerprints(&fixture), runtimes); // no GC
        assert!(fixture.layout.try_idle_installation().unwrap().is_none());
        assert!(!probe.exists()); // no version probe/activation
        candidate
    };
    drop(live);
    assert_prepared_ordinary(&fixture, &desktop, Some(&candidate), None);
    assert_denied(&fixture);
}

#[test]
fn historical_inactive_standby_refuses_active_standalone_failed_and_preserves_noop() {
    if !isolated("historical_inactive_standby_refuses_active_standalone_failed_and_preserves_noop")
    {
        return;
    }
    for case in ["noop", "active", "failed"] {
        let fixture = historical_ordinary_fixture();
        match case {
            "noop" => {}
            "active" => {
                install_prior_standalone(&fixture, true, "0.0.13");
            }
            "failed" => {
                install_prior_standalone(&fixture, false, "0.0.13");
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
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
            .unwrap();
        assert_eq!(authored.authored().is_none(), case == "noop");
        let before = installation_fingerprint(&fixture);
        let result = authored
            .publish_inactive_standby_with_interruption(&fixture.layout, |_, _| {
                panic!("no standby writer authority")
            });
        if case == "noop" {
            assert!(result.unwrap().is_none());
        } else {
            assert!(result.is_err());
        }
        assert_eq!(installation_fingerprint(&fixture), before);
    }
}

#[test]
fn historical_inactive_standby_refuses_foreign_layout_and_stale_source_or_cut_before_write() {
    if !isolated(
        "historical_inactive_standby_refuses_foreign_layout_and_stale_source_or_cut_before_write",
    ) {
        return;
    }
    for change in [
        "source",
        "candidate",
        "current",
        "standby",
        "pending",
        "foreign",
    ] {
        let fixture = historical_ordinary_fixture();
        let desktop = fixture.layout.active().unwrap();
        let old = install_prior_standalone(&fixture, false, "0.0.13");
        let archive = archive_source(&fixture);
        let old_failure =
            ordinary_image(&fixture, RuntimeKind::Desktop, "0.0.15", b"other failure");
        let foreign = (change == "foreign").then(historical_ordinary_fixture);
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
            .unwrap();
        match change {
            "source" => fs::write(
                archive.path().join("bin").join(crate::SERVER_BINARY),
                b"changed source",
            )
            .unwrap(),
            "candidate" => fs::write(
                authored.authored().unwrap().binary(crate::SERVER_BINARY),
                b"changed candidate",
            )
            .unwrap(),
            "current" => fixture.layout.activate(&desktop).unwrap(),
            "standby" => fixture.layout.set_standalone(&old).unwrap(),
            "pending" => {
                let mut pending =
                    waiting_pending(&old_failure, Some(&desktop), Some(&old)).unwrap();
                pending.fail(&interrupted());
                fixture
                    .layout
                    .write_pending_journal_at(&root, &PendingJournal::Ordinary(pending))
                    .unwrap();
            }
            "foreign" => {}
            _ => unreachable!(),
        }
        let before = installation_fingerprint(&fixture);
        let foreign_before = foreign.as_ref().map(installation_fingerprint);
        let layout = foreign
            .as_ref()
            .map_or(&fixture.layout, |other| &other.layout);
        assert!(
            authored
                .publish_inactive_standby_with_interruption(layout, |_, _| panic!(
                    "stale owner cannot stage"
                ))
                .is_err(),
            "{change}"
        );
        assert_eq!(installation_fingerprint(&fixture), before, "{change}");
        assert_eq!(
            foreign.as_ref().map(installation_fingerprint),
            foreign_before
        );
    }
}

#[test]
fn historical_inactive_standby_actual_staged_failure_cleans_only_owned_leaf() {
    if !isolated("historical_inactive_standby_actual_staged_failure_cleans_only_owned_leaf") {
        return;
    }
    for change in [
        "interrupt",
        "source",
        "substituted-leaf",
        "current",
        "old-standby",
    ] {
        let fixture = historical_ordinary_fixture();
        let desktop = fixture.layout.active().unwrap();
        let old = install_prior_standalone(&fixture, false, "0.0.13");
        let archive = archive_source(&fixture);
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let authored = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap()
            .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
            .unwrap();
        let runtimes = runtime_fingerprints(&fixture);
        let old_selector = identity(&standby_path(&fixture));
        let mut exact_before = None;
        let mut temporary = None;
        let result =
            authored.publish_inactive_standby_with_interruption(&fixture.layout, |at, path| {
                match at {
                    At::BeforeStage => {}
                    At::BeforeRename => {
                        assert_eq!(identity(&standby_path(&fixture)), old_selector);
                        match change {
                            "interrupt" => {}
                            "source" => fs::write(
                                archive.path().join("bin").join(crate::SERVER_BINARY),
                                b"source changed after staging",
                            )
                            .unwrap(),
                            "substituted-leaf" => {
                                let target = fs::read_link(path).unwrap();
                                fs::remove_file(path).unwrap();
                                symlink(target, path).unwrap();
                            }
                            "current" => fixture.layout.activate(&desktop).unwrap(),
                            "old-standby" => fixture.layout.set_standalone(&old).unwrap(),
                            _ => unreachable!(),
                        }
                        temporary = Some((path.to_path_buf(), identity(path)));
                        exact_before = Some((
                            UnchangedSelection::observe(&fixture),
                            identity(&standby_path(&fixture)),
                        ));
                        if change == "interrupt" {
                            return Err(interrupted());
                        }
                    }
                    _ => panic!("unknown staged cut must not rename"),
                }
                Ok(())
            });
        assert!(result.is_err(), "{change}");
        let (before, expected_selector) = exact_before.unwrap();
        assert_eq!(identity(&standby_path(&fixture)), expected_selector);
        assert_eq!(fixture.layout.active().unwrap().dir, desktop.dir);
        assert_eq!(fixture.layout.standalone().unwrap().dir, old.dir);
        let (path, expected) = temporary.unwrap();
        if change == "substituted-leaf" {
            assert_eq!(identity(&path), expected); // never unlink a foreign same-target symlink
        } else {
            assert!(fs::symlink_metadata(&path).is_err());
        }
        before.assert_same_except_standby(&fixture);
        assert_eq!(runtime_fingerprints(&fixture), runtimes);
        assert!(!fixture.journal().exists());
        assert!(fixture.layout.guard_ordinary_pending().is_err());
    }
}

#[test]
fn historical_inactive_standby_actual_postrename_unknown_never_reverts_or_acknowledges() {
    if !isolated(
        "historical_inactive_standby_actual_postrename_unknown_never_reverts_or_acknowledges",
    ) {
        return;
    }
    for change in ["interrupt", "source", "replaced-standby"] {
        let fixture = historical_ordinary_fixture();
        let desktop = fixture.layout.active().unwrap();
        install_prior_standalone(&fixture, false, "0.0.13");
        let archive = archive_source(&fixture);
        let (candidate, final_selector) = {
            let transaction = fixture.layout.installation_lock().unwrap();
            let root = File::open(fixture.layout.root()).unwrap();
            let authored = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &root)
                .unwrap()
                .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.14")
                .unwrap();
            let candidate = authored.authored().unwrap().clone();
            let before = UnchangedSelection::observe(&fixture);
            let runtimes = runtime_fingerprints(&fixture);
            let mut observed = None;
            let result =
                authored.publish_inactive_standby_with_interruption(&fixture.layout, |at, path| {
                    if at == At::AfterRename {
                        assert_eq!(path, standby_path(&fixture));
                        assert_eq!(fixture.layout.standalone().unwrap().dir, candidate.dir);
                        match change {
                            "interrupt" => {}
                            "source" => fs::write(
                                archive.path().join("bin").join(crate::SERVER_BINARY),
                                b"source changed after rename",
                            )
                            .unwrap(),
                            "replaced-standby" => {
                                fixture.layout.set_standalone(&candidate).unwrap()
                            }
                            _ => unreachable!(),
                        }
                        observed = Some(identity(path));
                        if change == "interrupt" {
                            return Err(interrupted());
                        }
                    }
                    Ok(())
                });
            assert!(result.is_err(), "{change}");
            let final_selector = observed.expect("actual after-rename boundary");
            assert_eq!(identity(&standby_path(&fixture)), final_selector);
            assert_eq!(fixture.layout.standalone().unwrap().dir, candidate.dir);
            before.assert_same_except_standby(&fixture);
            assert_eq!(runtime_fingerprints(&fixture), runtimes);
            (candidate, final_selector)
        };
        // A later exact read can recognize the actual selected standby;
        // it is not permission to replay the lost one-shot author or to
        // claim a positive acknowledgement for its unknown return.
        assert_prepared_ordinary(&fixture, &desktop, Some(&candidate), None);
        assert_eq!(identity(&standby_path(&fixture)), final_selector);
        assert_denied(&fixture);
    }
}
