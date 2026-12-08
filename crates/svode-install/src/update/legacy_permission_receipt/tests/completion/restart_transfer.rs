//! Native handoff fixtures for the prepared historical restart owner.

use super::*;
use crate::update::legacy_completion::{
    PublicationCheckpoint as Publish, RestartTransferCheckpoint as Transfer,
};

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

fn assert_exclusive(fixture: &Bootstrap) {
    let reader = File::open(fixture.layout.root()).unwrap();
    assert!(matches!(
        reader.try_lock_shared(),
        Err(TryLockError::WouldBlock)
    ));
}

fn assert_shared(fixture: &Bootstrap) {
    let reader = File::open(fixture.layout.root()).unwrap();
    assert!(reader.try_lock_shared().is_ok());
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
}

fn replace_exact_pending(fixture: &Bootstrap) {
    let path = fixture.layout.root().join("replacement-pending");
    fs::write(&path, fs::read(fixture.journal()).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(path, fixture.journal()).unwrap();
}

#[test]
fn historical_restart_transfer_native_parent_prior_and_same_ex_to_sh() {
    if !isolated("historical_restart_transfer_native_parent_prior_and_same_ex_to_sh") {
        return;
    }
    for standalone in [false, true] {
        let fixture = historical_ordinary_fixture();
        if !standalone {
            let standby = ordinary_image(
                &fixture,
                RuntimeKind::Standalone,
                "0.0.20",
                b"retained standby",
            );
            fixture.layout.set_standalone(&standby).unwrap();
        }
        let (mut pending, probe) = if standalone {
            let (_, _, pending, probe) =
                historical_standalone_pending(&fixture, Phase::Waiting, true);
            (pending, probe)
        } else {
            publication_pending(&fixture)
        };
        let mut prior = Some(native_prior_lease(&fixture));
        let prior_fd = prior.as_ref().unwrap().0.as_raw_fd();
        let inherited_prior = prior.as_ref().unwrap().0.try_clone().unwrap();
        let root_identity = identity(fixture.layout.root());
        let parent_identity = identity(fixture.layout.root().parent().unwrap());
        let stable_before = stable_reservation_namespace(&fixture);
        {
            let transaction = fixture.layout.installation_lock().unwrap();
            let read = fixture
                .layout
                .prepare_historical_ordinary(&transaction, &prior.as_ref().unwrap().0)
                .unwrap();
            read.confirm_waiting(&fixture.layout, "verified prior inventory".into())
                .unwrap();
        }
        let mut prepared = fixture
            .layout
            .reserve_historical_restart(
                &mut prior,
                |token| {
                    assert_eq!(token, Some("verified prior inventory"));
                    assert!(actual_ordinary_pending(&fixture).phase == Phase::Retiring);
                    assert_shared(&fixture);
                    true
                },
                || panic!("confirmed inventory is the actual decision"),
            )
            .unwrap()
            .unwrap();
        assert!(prior.is_none());
        pending.confirm("verified prior inventory".into());
        pending.phase = Phase::Retiring;
        assert!(actual_ordinary_pending(&fixture) == pending);
        assert_eq!(stable_reservation_namespace(&fixture), stable_before);
        assert!(fixture.layout.try_installation_lock().unwrap().is_none());
        assert_shared(&fixture);
        assert!(!probe.exists());
        let retiring = pending.clone();
        pending.phase = Phase::Booting;
        let candidate = fixture.layout.pending_runtime(&pending.candidate).unwrap();
        let expected_binary = candidate.server_binary();
        let mut acquired_fd = None;
        let mut stages = Vec::new();
        let (transaction, lease, binary) = prepared
            .publish_with_interruption(
                &fixture.layout,
                |at, descriptor| {
                    stages.push(at);
                    assert!(fixture.layout.try_installation_lock().unwrap().is_none());
                    match at {
                        Transfer::BeforeRelease => {
                            assert_eq!(descriptor.unwrap().as_raw_fd(), prior_fd);
                            assert_shared(&fixture);
                            assert!(actual_ordinary_pending(&fixture) == retiring);
                        }
                        Transfer::AfterRelease => {
                            assert!(descriptor.is_none());
                            // Explicitly unlocking the original ofd also
                            // clears its inherited duplicate, not a new reader.
                            assert!(fixture.layout.try_idle_installation().unwrap().is_some());
                            assert!(actual_ordinary_pending(&fixture) == retiring);
                        }
                        Transfer::Exclusive => {
                            let descriptor = descriptor.unwrap();
                            assert_eq!(descriptor.metadata().unwrap().ino(), root_identity.inode);
                            assert_eq!(descriptor.metadata().unwrap().dev(), root_identity.device);
                            acquired_fd = Some(descriptor.as_raw_fd());
                            assert_exclusive(&fixture);
                            assert!(actual_ordinary_pending(&fixture) == retiring);
                            assert!(!probe.exists());
                        }
                        Transfer::BeforeShared => {
                            assert_eq!(descriptor.unwrap().as_raw_fd(), acquired_fd.unwrap());
                            assert_exclusive(&fixture);
                            assert!(actual_ordinary_pending(&fixture) == pending);
                            assert_eq!(fixture.layout.active().unwrap().dir, candidate.dir);
                        }
                        Transfer::Shared => {
                            assert_eq!(descriptor.unwrap().as_raw_fd(), acquired_fd.unwrap());
                            assert_shared(&fixture);
                            assert!(actual_ordinary_pending(&fixture) == pending);
                        }
                    }
                    Ok(())
                },
                |at, _| {
                    assert_exclusive(&fixture);
                    match at {
                        Publish::BeforePhaseWrite | Publish::BeforePhaseRename => {
                            assert!(actual_ordinary_pending(&fixture) == retiring);
                            assert!(!probe.exists());
                        }
                        Publish::AfterPhaseRename => {
                            // Booting is durable before any probe or
                            // launcher/selector publication.
                            assert!(actual_ordinary_pending(&fixture) == pending);
                            assert!(!probe.exists());
                        }
                        Publish::BeforeStage | Publish::BeforeRename | Publish::AfterRename => {
                            assert!(actual_ordinary_pending(&fixture) == pending);
                            assert_eq!(fs::read(&probe).unwrap(), b"x");
                        }
                        Publish::BeforeRemovePending | Publish::AfterRemovePending => {
                            panic!("live restart must retain Booting")
                        }
                    }
                    Ok(())
                },
            )
            .unwrap();
        assert!(
            stages
                == [
                    Transfer::BeforeRelease,
                    Transfer::AfterRelease,
                    Transfer::Exclusive,
                    Transfer::BeforeShared,
                    Transfer::Shared,
                ]
        );
        assert!(prepared.publish(&fixture.layout).is_err());
        assert_eq!(lease.as_raw_fd(), acquired_fd.unwrap());
        assert_eq!(transaction.metadata().unwrap().ino(), parent_identity.inode);
        assert_eq!(
            transaction.metadata().unwrap().dev(),
            parent_identity.device
        );
        assert_eq!(binary, expected_binary);
        assert_eq!(fixture.layout.active().unwrap().dir, candidate.dir);
        assert_eq!(
            fixture
                .layout
                .standalone()
                .as_ref()
                .map(|standby| runtime_id(standby).unwrap().to_owned()),
            if standalone {
                Some(pending.candidate.clone())
            } else {
                pending.standalone.clone()
            }
        );
        for name in crate::LAUNCHERS {
            assert_eq!(
                fs::read(fixture.layout.launcher(name)).unwrap(),
                fs::read(candidate.binary(LAUNCHER_BINARY)).unwrap()
            );
        }
        assert_eq!(fs::read(probe).unwrap(), b"x");
        assert!(actual_ordinary_pending(&fixture) == pending);
        assert_eq!(snapshot(&completed(&fixture)), stable_before.0);
        assert_eq!(runtime_fingerprints(&fixture), stable_before.5);
        assert_eq!(
            crate::legacy_retirement::historical_tree_fingerprint(
                &fixture.layout.root().join(".legacy-retired"),
            )
            .unwrap(),
            stable_before.4
        );
        assert_eq!(
            candidate.record.legacy_lineage_sha256,
            completed_record(&fixture).migration_lineage_sha256
        );
        assert!(fixture.layout.try_installation_lock().unwrap().is_none());
        assert_shared(&fixture);
        drop(transaction);
        assert!(fixture.layout.try_installation_lock().unwrap().is_some());
        // The returned native shared descriptor, not a dangling clone of
        // the old one, continues to prevent any idle publisher.
        assert_shared(&fixture);
        drop(lease);
        assert!(fixture.layout.try_idle_installation().unwrap().is_some());
        drop(inherited_prior);
        assert_prepared_ordinary(
            &fixture,
            &candidate,
            fixture.layout.standalone().as_ref(),
            Some(&pending),
        );
        assert_denied(&fixture);
        assert!(actual_ordinary_pending(&fixture) == pending);
    }
}

#[test]
fn historical_restart_transfer_other_reader_is_not_released_or_published() {
    if !isolated("historical_restart_transfer_other_reader_is_not_released_or_published") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let (mut pending, probe) = publication_pending(&fixture);
    let mut prior = Some(native_prior_lease(&fixture));
    let inherited_prior = prior.as_ref().unwrap().0.try_clone().unwrap();
    let other = File::open(fixture.layout.root()).unwrap();
    other.lock_shared().unwrap();
    let mut prepared = fixture
        .layout
        .reserve_historical_restart(&mut prior, |token| token.is_none(), || false)
        .unwrap()
        .unwrap();
    pending.phase = Phase::Retiring;
    let before = installation_fingerprint(&fixture);
    assert!(prior.is_none());
    assert_eq!(
        prepared.publish(&fixture.layout).unwrap_err().code,
        "INSTALL_RUNTIME_BUSY"
    );
    assert!(actual_ordinary_pending(&fixture) == pending);
    assert_eq!(installation_fingerprint(&fixture), before);
    assert!(!probe.exists());
    assert!(prepared.publish(&fixture.layout).is_err());
    assert!(fixture.layout.try_idle_installation().unwrap().is_none());
    // Only that different open reader remains locked; the explicitly
    // released original ofd/inherited duplicate is no longer a reader.
    drop(other);
    assert!(fixture.layout.try_idle_installation().unwrap().is_some());
    drop(inherited_prior);
    assert!(fixture.layout.try_installation_lock().unwrap().is_some());
    assert_denied(&fixture);
}

#[test]
fn historical_restart_transfer_refuses_foreign_or_unaccepted_without_unlock() {
    if !isolated("historical_restart_transfer_refuses_foreign_or_unaccepted_without_unlock") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let (pending, probe) = publication_pending(&fixture);
    let mut prior = Some(native_prior_lease(&fixture));
    let before = installation_fingerprint(&fixture);
    let parent = fixture.layout.installation_lock().unwrap();
    assert!(
        fixture
            .layout
            .reserve_historical_restart(
                &mut prior,
                |_| panic!("foreign parent transaction"),
                || panic!("foreign parent transaction"),
            )
            .unwrap()
            .is_none()
    );
    assert!(prior.is_some());
    drop(parent);
    let foreign_temp = tempfile::tempdir().unwrap();
    let foreign = File::open(foreign_temp.path()).unwrap();
    foreign.lock_shared().unwrap();
    let mut foreign_lease = Some(RuntimeLease(foreign));
    assert!(
        fixture
            .layout
            .reserve_historical_restart(
                &mut foreign_lease,
                |_| panic!("foreign root"),
                || panic!("foreign root"),
            )
            .is_err()
    );
    assert!(foreign_lease.is_some());
    assert!(matches!(
        File::open(foreign_temp.path()).unwrap().try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    assert!(
        fixture
            .layout
            .reserve_historical_restart(
                &mut None,
                |_| panic!("missing lease"),
                || panic!("missing lease"),
            )
            .is_err()
    );
    assert_eq!(installation_fingerprint(&fixture), before);
    assert!(
        fixture
            .layout
            .reserve_historical_restart(&mut prior, |_| false, || false)
            .unwrap()
            .is_none()
    );
    assert!(prior.is_some());
    assert!(actual_ordinary_pending(&fixture) == pending);
    // Durable Retiring alone (e.g. an abandoned reservation) is not
    // a positive reservation, and cannot mint the owning handoff.
    let mut retiring = pending;
    retiring.phase = Phase::Retiring;
    let abandoned = fixture
        .layout
        .reserve_historical_restart(&mut prior, |_| true, || false)
        .unwrap()
        .unwrap();
    assert!(prior.is_none());
    assert!(actual_ordinary_pending(&fixture) == retiring);
    // Abandon the actual reservation without explicitly publishing it,
    // then observe the durable Retiring under a fresh actual SH lease.
    drop(abandoned);
    prior = Some(native_prior_lease(&fixture));
    let before = installation_fingerprint(&fixture);
    assert!(
        fixture
            .layout
            .reserve_historical_restart(
                &mut prior,
                |_| panic!("no replay of Retiring"),
                || panic!("no replay of Retiring"),
            )
            .unwrap()
            .is_none()
    );
    assert!(prior.is_some());
    assert_shared(&fixture);
    assert_eq!(installation_fingerprint(&fixture), before);
    assert!(!probe.exists());
    drop(prior);
    assert_denied(&fixture);
}

#[test]
fn historical_restart_transfer_stale_exact_bytes_or_replaced_root_never_boots() {
    if !isolated("historical_restart_transfer_stale_exact_bytes_or_replaced_root_never_boots") {
        return;
    }
    for boundary in [
        Transfer::BeforeRelease,
        Transfer::Exclusive,
        Transfer::AfterRelease,
    ] {
        let fixture = historical_ordinary_fixture();
        let (mut pending, probe) = publication_pending(&fixture);
        let mut prior = Some(native_prior_lease(&fixture));
        let mut inherited_prior = Some(prior.as_ref().unwrap().0.try_clone().unwrap());
        let mut prepared = fixture
            .layout
            .reserve_historical_restart(&mut prior, |_| true, || false)
            .unwrap()
            .unwrap();
        pending.phase = Phase::Retiring;
        let slot = snapshot(&fixture.journal());
        let old_root = fixture.layout.root().with_file_name("replaced-old-root");
        let stable = stable_reservation_namespace(&fixture);
        let mut changed = false;
        assert!(
            prepared
                .publish_with_interruption(
                    &fixture.layout,
                    |at, _| {
                        if at == boundary {
                            assert!(!changed);
                            changed = true;
                            if at == Transfer::AfterRelease {
                                fs::rename(fixture.layout.root(), &old_root).unwrap();
                                fs::create_dir(fixture.layout.root()).unwrap();
                            } else {
                                replace_exact_pending(&fixture);
                            }
                        }
                        Ok(())
                    },
                    |_, _| panic!("stale reservation cannot write Booting"),
                )
                .is_err()
        );
        assert!(changed);
        assert!(!probe.exists());
        if boundary == Transfer::BeforeRelease {
            assert!(fixture.layout.try_installation_lock().unwrap().is_none());
            assert!(fixture.layout.try_idle_installation().unwrap().is_none());
            drop(inherited_prior.take());
            // The actual prior descriptor, not just an inherited
            // duplicate, is still owned on the pre-release refusal.
            assert!(fixture.layout.try_idle_installation().unwrap().is_none());
        } else {
            assert!(fixture.layout.try_installation_lock().unwrap().is_some());
        }
        assert!(prepared.publish(&fixture.layout).is_err()); // sticky; no newer proof
        drop(prepared);
        if boundary == Transfer::AfterRelease {
            assert!(!fixture.journal().exists());
            assert_eq!(snapshot(&old_root.join(PENDING)), slot);
            assert!(!fixture.layout.root().join(layout::CURRENT).exists());
            assert!(!fixture.layout.root().join(COMPLETED_RECEIPT).exists());
        } else {
            assert!(actual_ordinary_pending(&fixture) == pending);
            assert_eq!(fs::read(fixture.journal()).unwrap(), slot.0);
            assert_ne!(identity(&fixture.journal()).inode, slot.1.inode);
            assert_eq!(stable_reservation_namespace(&fixture), stable);
            assert_denied(&fixture);
        }
        assert!(fixture.layout.try_idle_installation().unwrap().is_some());
        // After explicit release, an inherited prior duplicate cannot
        // retain SH; before it we proved the original owner held SH.
        drop(inherited_prior);
        assert!(fixture.layout.try_idle_installation().unwrap().is_some());
    }
}

#[test]
fn historical_restart_transfer_known_probe_and_native_write_failure_restore_failed() {
    if !isolated("historical_restart_transfer_known_probe_and_native_write_failure_restore_failed")
    {
        return;
    }
    for write_failure in [false, true] {
        if write_failure && unsafe { libc::geteuid() } == 0 {
            // A privileged process may write the read-only directory.
            continue;
        }
        let fixture = historical_ordinary_fixture();
        let (previous, _, mut pending, probe) =
            historical_standalone_pending(&fixture, Phase::Waiting, write_failure);
        let bin = fixture.layout.root().join("bin");
        if write_failure {
            // Actual native stable writer error before a leaf rename, not
            // an injected failure pretending to prove no effect.
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o555)).unwrap();
        }
        let mut prior = Some(native_prior_lease(&fixture));
        let stable = stable_reservation_namespace(&fixture);
        let mut prepared = fixture
            .layout
            .reserve_historical_restart(&mut prior, |_| true, || false)
            .unwrap()
            .unwrap();
        pending.phase = Phase::Booting;
        let mut booting = false;
        let error = prepared
            .publish_with_interruption(
                &fixture.layout,
                |_, _| Ok(()),
                |at, _| {
                    assert_exclusive(&fixture);
                    if at == Publish::AfterPhaseRename && !booting {
                        assert!(actual_ordinary_pending(&fixture) == pending);
                        assert!(!probe.exists());
                        booting = true;
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(booting);
        assert_eq!(
            error.code,
            if write_failure {
                "INSTALL_IO_ERROR"
            } else {
                "INSTALL_RUNTIME_START_FAILED"
            }
        );
        pending.fail(&error);
        assert_restored_pending(&fixture, &previous, &pending);
        assert_eq!(stable_reservation_namespace(&fixture), stable);
        assert_eq!(fs::read(&probe).unwrap(), b"x");
        assert!(fixture.layout.try_idle_installation().unwrap().is_some());
        if write_failure {
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_denied(&fixture);
    }
}

#[test]
fn historical_restart_transfer_unknown_phase_leaf_or_shared_ack_retains_exact_booting() {
    if !isolated(
        "historical_restart_transfer_unknown_phase_leaf_or_shared_ack_retains_exact_booting",
    ) {
        return;
    }
    for boundary in ["phase", "launcher", "shared", "shared-mutated"] {
        let fixture = historical_ordinary_fixture();
        let (previous, candidate, mut pending, probe) =
            historical_desktop_pending_phase(&fixture, Phase::Waiting);
        let mut prior = Some(native_prior_lease(&fixture));
        let mut prepared = fixture
            .layout
            .reserve_historical_restart(&mut prior, |_| true, || false)
            .unwrap()
            .unwrap();
        pending.phase = Phase::Booting;
        let receipt = snapshot(&completed(&fixture));
        let runtimes = runtime_fingerprints(&fixture);
        let faulted = std::cell::Cell::new(false);
        assert!(
            prepared
                .publish_with_interruption(
                    &fixture.layout,
                    |at, _| {
                        if at == Transfer::Shared && boundary.starts_with("shared") {
                            faulted.set(true);
                            assert_shared(&fixture);
                            if boundary == "shared-mutated" {
                                replace_exact_pending(&fixture);
                            } else {
                                return Err(interrupted());
                            }
                        }
                        Ok(())
                    },
                    |at, actual| {
                        if boundary == "phase" && at == Publish::AfterPhaseRename
                            || boundary == "launcher"
                                && at == Publish::AfterRename
                                && actual == fixture.layout.launcher("svode")
                        {
                            faulted.set(true);
                            return Err(interrupted());
                        }
                        Ok(())
                    },
                )
                .is_err()
        );
        assert!(faulted.get());
        assert!(actual_ordinary_pending(&fixture) == pending);
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(runtime_fingerprints(&fixture), runtimes);
        let current = fixture.layout.active().unwrap();
        assert_eq!(
            current.dir,
            if boundary.starts_with("shared") {
                candidate.dir
            } else {
                previous.dir.clone()
            }
        );
        assert_eq!(probe.exists(), boundary != "phase");
        assert!(fixture.layout.try_idle_installation().unwrap().is_some());
        // There was no synthesized Failed after an uncertain transfer.
        // The already existing idle recovery owner must explicitly roll
        // back this exact Booting operation, preserving both generations.
        assert!(!publish_historical_waiting(&fixture).unwrap());
        pending.fail(&interrupted_restart());
        assert_restored_pending(&fixture, &previous, &pending);
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(runtime_fingerprints(&fixture), runtimes);
        assert_eq!(probe.exists(), boundary != "phase"); // no replay
    }
}
