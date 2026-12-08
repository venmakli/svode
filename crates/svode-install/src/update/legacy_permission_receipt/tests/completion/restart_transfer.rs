//! Native handoff fixtures for the prepared historical restart owner.

use super::*;
use crate::update::legacy_completion::{
    PublicationCheckpoint as Publish, RestartTransferCheckpoint as Transfer,
};

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

fn assert_booting_origin(fixture: &Bootstrap, expected: &Pending) -> Pending {
    let actual = actual_ordinary_pending(fixture);
    let mut plain = actual.clone();
    let origin = plain
        .historical_restart_origin
        .take()
        .expect("actual historical Booting origin");
    assert!(plain == *expected);
    assert_eq!(origin.pid, std::process::id());
    assert_eq!(origin.root.inode, identity(fixture.layout.root()).inode);
    assert_eq!(origin.root.device, identity(fixture.layout.root()).device);
    assert!(origin.root_fd >= 3 && origin.channel_fd >= 3);
    crate::legacy_transition::validate_digest(&origin.digest).unwrap();
    actual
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
        let (transaction, lease, binary, inherited) = prepared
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
                            assert_booting_origin(&fixture, &pending);
                            assert_eq!(fixture.layout.active().unwrap().dir, candidate.dir);
                        }
                        Transfer::Shared => {
                            assert_eq!(descriptor.unwrap().as_raw_fd(), acquired_fd.unwrap());
                            assert_shared(&fixture);
                            assert_booting_origin(&fixture, &pending);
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
                            assert_booting_origin(&fixture, &pending);
                            assert!(!probe.exists());
                        }
                        Publish::BeforeStage | Publish::BeforeRename | Publish::AfterRename => {
                            assert_booting_origin(&fixture, &pending);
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
        pending = assert_booting_origin(&fixture, &pending);
        let origin = pending.historical_restart_origin.as_ref().unwrap();
        assert_eq!(origin.root_fd, lease.as_raw_fd());
        assert_eq!(origin.channel_fd, inherited.as_raw_fd());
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
        assert_shared(&fixture);
        drop(inherited);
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
                        assert_booting_origin(&fixture, &pending);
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
        pending = assert_booting_origin(&fixture, &pending);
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

fn actual_origin_handoff(fixture: &Bootstrap) -> (Pending, File, File, PathBuf, File) {
    let (pending, _) = publication_pending(fixture);
    origin_handoff_for_pending(fixture, pending)
}

fn origin_handoff_for_pending(
    fixture: &Bootstrap,
    mut pending: Pending,
) -> (Pending, File, File, PathBuf, File) {
    let mut prior = Some(native_prior_lease(fixture));
    let mut prepared = fixture
        .layout
        .reserve_historical_restart(&mut prior, |_| true, || false)
        .unwrap()
        .unwrap();
    assert!(prior.is_none());
    let (transaction, root, binary, channel) = prepared.publish(&fixture.layout).unwrap();
    pending.phase = Phase::Booting;
    pending = assert_booting_origin(fixture, &pending);
    let origin = pending.historical_restart_origin.as_ref().unwrap();
    assert_eq!(origin.root_fd, root.as_raw_fd());
    assert_eq!(origin.channel_fd, channel.as_raw_fd());
    (pending, transaction, root, binary, channel)
}

fn assert_cloexec(file: &File) {
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
}

fn inherit_only(file: &File) {
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0);
    assert_eq!(
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, flags & !libc::FD_CLOEXEC) },
        0
    );
}

#[test]
fn historical_restart_origin_actual_same_pid_exec_retains_original_native_root() {
    use std::os::unix::process::CommandExt;
    const STAGE: &str = "SVODE_TEST_HISTORICAL_ORIGIN_EXEC_STAGE";
    const ROOT: &str = "SVODE_TEST_HISTORICAL_ORIGIN_ROOT";
    const CANDIDATE: &str = "SVODE_TEST_HISTORICAL_ORIGIN_CANDIDATE";
    const DESCRIPTOR: &str = "SVODE_TEST_HISTORICAL_ORIGIN_DESCRIPTOR";
    const PID: &str = "SVODE_TEST_HISTORICAL_ORIGIN_PID";
    let name = format!(
        "{}::historical_restart_origin_actual_same_pid_exec_retains_original_native_root",
        module_path!().split_once("::").unwrap().1
    );
    match std::env::var(STAGE).as_deref() {
        Ok("inherited") => {
            let layout = Layout::at(PathBuf::from(std::env::var_os(ROOT).unwrap()));
            let candidate = std::env::var(CANDIDATE).unwrap();
            let fd: i32 = std::env::var(DESCRIPTOR).unwrap().parse().unwrap();
            let pid: u32 = std::env::var(PID).unwrap().parse().unwrap();
            assert_eq!(pid, std::process::id()); // real exec, not spawn
            assert!(fd >= 3 && unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0);
            // The original root was CLOEXEC. Only the native right still
            // queued in the inherited socket prevents idle acquisition.
            assert!(layout.try_idle_installation().unwrap().is_none());
            assert!(layout.try_installation_lock().unwrap().is_some());
            // SAFETY: this exact disposable test exec inherited one owned
            // descriptor, with no other File owner in the new process.
            let channel = unsafe { File::from_raw_fd(fd) };
            let origin = layout
                .take_historical_restart_origin(&candidate, channel)
                .unwrap();
            assert_cloexec(origin.root());
            assert_eq!(
                origin.root().metadata().unwrap().ino(),
                fs::metadata(layout.root()).unwrap().ino()
            );
            assert_eq!(
                origin.candidate_binary(),
                layout
                    .runtime_dir(&candidate)
                    .join("bin")
                    .join(crate::SERVER_BINARY)
            );
            assert!(layout.try_idle_installation().unwrap().is_none());
            assert!(layout.try_installation_lock().unwrap().is_none());
            assert!(layout.guard_ordinary_pending().is_err()); // no activation
            drop(origin);
            assert!(layout.try_idle_installation().unwrap().is_some());
            assert!(layout.try_installation_lock().unwrap().is_some());
        }
        Ok("publish") => {
            // SAFETY: isolated subprocess, same convention as child_at.
            unsafe { libc::umask(0o002) };
            let fixture = historical_ordinary_fixture();
            let (pending, transaction, root, _, channel) = actual_origin_handoff(&fixture);
            assert_cloexec(&transaction);
            assert_cloexec(&root);
            assert_cloexec(&channel);
            inherit_only(&channel);
            let error = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--include-ignored"])
                .env(STAGE, "inherited")
                .env(ROOT, fixture.layout.root())
                .env(CANDIDATE, pending.candidate)
                .env(DESCRIPTOR, channel.as_raw_fd().to_string())
                .env(PID, std::process::id().to_string())
                .exec();
            panic!("disposable test exec failed: {error}");
        }
        _ => {
            // The fixture's nested tempdirs survive the real same-PID exec
            // without destructors; this outer owner always cleans them.
            let scratch = tempfile::tempdir().unwrap();
            assert!(
                Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &name, "--include-ignored"])
                    .env(STAGE, "publish")
                    .env("TMPDIR", scratch.path())
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
}

#[test]
fn historical_restart_origin_refuses_same_root_foreign_descriptor_and_replay() {
    if !isolated("historical_restart_origin_refuses_same_root_foreign_descriptor_and_replay") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let (pending, transaction, root, _, channel) = actual_origin_handoff(&fixture);
    let duplicate = channel.try_clone().unwrap();
    assert_ne!(duplicate.as_raw_fd(), channel.as_raw_fd());
    drop(transaction);
    drop(root);
    assert_shared(&fixture);
    let before = snapshot(&fixture.journal());
    // An independently opened *same physical root* is not the capability.
    assert!(
        fixture
            .layout
            .take_historical_restart_origin(
                &pending.candidate,
                File::open(fixture.layout.root()).unwrap(),
            )
            .is_err()
    );
    assert_shared(&fixture);
    // An unrelated anonymous socket cannot forge the actual inherited
    // channel identity or its one-use secret. Keep the real queue live.
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    drop(a);
    assert!(
        fixture
            .layout
            .take_historical_restart_origin(
                &pending.candidate,
                File::from(std::os::fd::OwnedFd::from(b)),
            )
            .is_err()
    );
    assert_shared(&fixture);
    // A wrong numeric inherited channel is consumed/refused, even if it
    // aliases that endpoint. No retry can reconstruct its exhausted right.
    assert!(
        fixture
            .layout
            .take_historical_restart_origin(&pending.candidate, duplicate)
            .is_err()
    );
    assert!(fixture.layout.try_idle_installation().unwrap().is_some());
    assert!(
        fixture
            .layout
            .take_historical_restart_origin(&pending.candidate, channel)
            .is_err()
    );
    assert_eq!(snapshot(&fixture.journal()), before);
    assert_denied(&fixture);
}

#[test]
fn historical_restart_origin_refuses_same_bytes_replacement_and_wrong_candidate() {
    if !isolated("historical_restart_origin_refuses_same_bytes_replacement_and_wrong_candidate") {
        return;
    }
    for replace in [false, true] {
        let fixture = historical_ordinary_fixture();
        let previous = fixture.layout.active().unwrap();
        let (mut pending, transaction, root, _, channel) = actual_origin_handoff(&fixture);
        let receipt = snapshot(&completed(&fixture));
        let runtimes = runtime_fingerprints(&fixture);
        drop(transaction);
        drop(root);
        if replace {
            // The bytes and logical runtime IDs still match, but the
            // accepted post-publication native cut no longer does.
            replace_exact_pending(&fixture);
        }
        let before = snapshot(&fixture.journal());
        assert!(
            fixture
                .layout
                .take_historical_restart_origin(
                    if replace {
                        &pending.candidate
                    } else {
                        pending.previous.as_ref().unwrap()
                    },
                    channel,
                )
                .is_err()
        );
        assert_eq!(snapshot(&fixture.journal()), before);
        assert_shared_after_abandonment_and_rollback(&fixture, &previous, &mut pending);
        assert_eq!(snapshot(&completed(&fixture)), receipt);
        assert_eq!(runtime_fingerprints(&fixture), runtimes);
    }
}

fn assert_shared_after_abandonment_and_rollback(
    fixture: &Bootstrap,
    previous: &Runtime,
    pending: &mut Pending,
) {
    // Only the existing actual idle recovery owner may restore this cut;
    // a rejected inherited channel made no journal/selector mutation.
    assert!(fixture.layout.try_idle_installation().unwrap().is_some());
    assert!(!publish_historical_waiting(fixture).unwrap());
    pending.fail(&interrupted_restart());
    assert_restored_pending(fixture, previous, pending);
    assert!(
        actual_ordinary_pending(fixture)
            .historical_restart_origin
            .is_none()
    );
    assert_denied(fixture);
}

#[test]
fn historical_restart_origin_wrong_pid_and_abandoned_channel_recover_existing_booting() {
    const WRONG_PID: &str = "SVODE_TEST_HISTORICAL_ORIGIN_WRONG_PID";
    const ROOT: &str = "SVODE_TEST_HISTORICAL_ORIGIN_WRONG_ROOT";
    const CANDIDATE: &str = "SVODE_TEST_HISTORICAL_ORIGIN_WRONG_CANDIDATE";
    const FD: &str = "SVODE_TEST_HISTORICAL_ORIGIN_WRONG_FD";
    if let Ok(parent) = std::env::var(WRONG_PID) {
        assert_ne!(parent.parse::<u32>().unwrap(), std::process::id());
        let layout = Layout::at(PathBuf::from(std::env::var_os(ROOT).unwrap()));
        let id = std::env::var(CANDIDATE).unwrap();
        let fd = std::env::var(FD).unwrap().parse::<i32>().unwrap();
        assert!(fd >= 3 && unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0);
        assert!(layout.try_idle_installation().unwrap().is_none());
        // SAFETY: disposable spawned test child owns this inherited fd.
        let channel = unsafe { File::from_raw_fd(fd) };
        assert!(layout.take_historical_restart_origin(&id, channel).is_err());
        return;
    }
    let name = "historical_restart_origin_wrong_pid_and_abandoned_channel_recover_existing_booting";
    if !isolated(name) {
        return;
    }
    for spawn in [false, true] {
        let fixture = historical_ordinary_fixture();
        let previous = fixture.layout.active().unwrap();
        let (mut pending, transaction, root, _, channel) = actual_origin_handoff(&fixture);
        let before = snapshot(&fixture.journal());
        drop(transaction);
        drop(root);
        assert_shared(&fixture);
        if spawn {
            let name = format!("{}::{name}", module_path!().split_once("::").unwrap().1);
            inherit_only(&channel);
            assert!(
                Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &name, "--include-ignored"])
                    .env(WRONG_PID, std::process::id().to_string())
                    .env(ROOT, fixture.layout.root())
                    .env(CANDIDATE, &pending.candidate)
                    .env(FD, channel.as_raw_fd().to_string())
                    .status()
                    .unwrap()
                    .success()
            );
        }
        drop(channel); // either unclaimed or consumed by the wrong PID
        assert_eq!(snapshot(&fixture.journal()), before);
        assert_shared_after_abandonment_and_rollback(&fixture, &previous, &mut pending);
    }
}

#[test]
fn historical_restart_origin_reserved_schema_never_downgrades_to_ordinary() {
    if !isolated("historical_restart_origin_reserved_schema_never_downgrades_to_ordinary") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let (pending, transaction, root, _, channel) = actual_origin_handoff(&fixture);
    // The optional origin indirection changes only Pending's in-memory
    // size, never the exact nonsecret origin bytes used by its digest.
    assert_eq!(
        serde_json::to_vec(&pending.historical_restart_origin).unwrap(),
        serde_json::to_vec(&pending.historical_restart_origin.as_deref()).unwrap(),
    );
    let json = serde_json::to_value(&pending).unwrap();
    let bytes = serde_json::to_vec(&pending).unwrap();
    assert!(PendingJournal::decode(&bytes).unwrap().ordinary().is_err());
    for change in [
        "waiting",
        "retiring",
        "failed",
        "null",
        "unknown",
        "wrong digest",
    ] {
        let mut malformed = json.clone();
        match change {
            "null" => malformed["historical_restart_origin"] = serde_json::Value::Null,
            "unknown" => {
                malformed["historical_restart_origin"]["unknown"] = serde_json::Value::Bool(true)
            }
            "wrong digest" => {
                malformed["historical_restart_origin"]["digest"] =
                    serde_json::Value::String("".into())
            }
            phase => malformed["phase"] = serde_json::Value::String(phase.into()),
        }
        assert!(PendingJournal::decode(&serde_json::to_vec(&malformed).unwrap()).is_err());
    }
    let mut plain = pending.clone();
    plain.historical_restart_origin = None;
    let ordinary = serde_json::to_vec(&plain).unwrap();
    assert!(!String::from_utf8_lossy(&ordinary).contains("historical_restart_origin"));
    assert!(
        PendingJournal::decode(&ordinary)
            .unwrap()
            .ordinary()
            .unwrap()
            == plain
    );
    let unlineaged = Bootstrap::synthetic();
    assert!(unlineaged.layout.guard_ordinary_pending().is_ok());
    write_ordinary_fixture_pending(&unlineaged, &pending);
    assert!(unlineaged.layout.guard_ordinary_pending().is_err());
    drop((transaction, root, channel));
}

#[test]
fn historical_restart_origin_valid_claim_consumes_native_right_exactly_once() {
    if !isolated("historical_restart_origin_valid_claim_consumes_native_right_exactly_once") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let (pending, transaction, root, _, channel) = actual_origin_handoff(&fixture);
    let duplicate = channel.try_clone().unwrap();
    drop(transaction);
    drop(root);
    let independent = File::open(fixture.layout.root()).unwrap();
    assert_shared(&fixture);
    let acquired = fixture
        .layout
        .take_historical_restart_origin(&pending.candidate, channel)
        .unwrap();
    assert_ne!(acquired.root().as_raw_fd(), independent.as_raw_fd());
    assert_cloexec(acquired.root());
    assert_shared(&fixture);
    assert!(
        fixture
            .layout
            .take_historical_restart_origin(&pending.candidate, duplicate)
            .is_err()
    );
    drop(independent);
    assert_shared(&fixture);
    drop(acquired);
    assert!(fixture.layout.try_idle_installation().unwrap().is_some());
    assert!(actual_ordinary_pending(&fixture) == pending); // no activation/finish
}

/// This paired native fixture deliberately depends on an actual scoped
/// server test executable, not a shell probe or synthetic loaded proof.
/// Build with cargo test -p svode-server --test historical_restart_candidate
/// --no-run and pass the resulting executable to this exact ignored test.
#[test]
#[ignore = "requires the paired native svode-server candidate executable"]
fn historical_inherited_candidate_actual_native_transitions() {
    use std::os::unix::process::CommandExt;
    const ARTIFACT: &str = "SVODE_TEST_HISTORICAL_CANDIDATE_BIN";
    const CASE: &str = "SVODE_TEST_HISTORICAL_CANDIDATE_CASE";
    const STAGE: &str = "SVODE_TEST_HISTORICAL_CANDIDATE_PUBLISH";
    const REPORT: &str = "SVODE_TEST_HISTORICAL_CANDIDATE_REPORT";
    let artifact = PathBuf::from(std::env::var_os(ARTIFACT).expect("paired native server fixture"))
        .canonicalize()
        .unwrap();
    let name = format!(
        "{}::historical_inherited_candidate_actual_native_transitions",
        module_path!().split_once("::").unwrap().1
    );
    if std::env::var(STAGE).as_deref() == Ok(&name) {
        // SAFETY: this isolated publisher process owns its fixture umask.
        unsafe { libc::umask(0o002) };
        let case = std::env::var(CASE).unwrap();
        let fixture = historical_ordinary_fixture();
        let previous = fixture.layout.active().unwrap().server_binary();
        let original = fs::read(&artifact).unwrap();
        svode_testkit::write_executable(fixture.bin.join(crate::SERVER_BINARY), &original).unwrap();
        fs::write(fixture.bin.join(LAUNCHER_BINARY), b"later native launcher").unwrap();
        let pending = stage_historical_waiting(
            &fixture,
            &DesktopRuntime {
                version: "0.0.13",
                ..fixture.desktop()
            },
        );
        let (pending, transaction, root, binary, channel) =
            origin_handoff_for_pending(&fixture, pending);
        assert_eq!(fs::read(&binary).unwrap(), original);
        assert_cloexec(&transaction);
        assert_cloexec(&root);
        assert_cloexec(&channel);
        fs::write(
            PathBuf::from(std::env::var_os(REPORT).unwrap()),
            fixture.layout.root().as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        let foreign = if case == "foreign-root" {
            Some(File::open(fixture.layout.root()).unwrap())
        } else {
            None
        };
        let inherited = foreign.as_ref().unwrap_or(&channel);
        inherit_only(inherited);
        let candidate_id = if case == "wrong-candidate" {
            "foreign candidate"
        } else {
            &pending.candidate
        };
        // The real candidate executable is itself the accepting Rust test
        // owner, and honors the existing --version probe. In the negative
        // loaded-source case the original artifact contains the same bytes
        // but is not the verified candidate generation.
        let executable = if case == "wrong-loaded" {
            artifact
        } else {
            binary.clone()
        };
        let error = Command::new(executable)
            .env(CASE, &case)
            .env(
                "SVODE_INSTALL_RESTART",
                format!("{candidate_id}:{}", inherited.as_raw_fd()),
            )
            .env(
                "SVODE_TEST_HISTORICAL_CANDIDATE_ROOT",
                fixture.layout.root(),
            )
            .env(
                "SVODE_TEST_HISTORICAL_CANDIDATE_PID",
                std::process::id().to_string(),
            )
            .env("SVODE_TEST_HISTORICAL_CANDIDATE_BINARY", &binary)
            .env("SVODE_TEST_HISTORICAL_CANDIDATE_PREVIOUS", previous)
            .exec();
        panic!("disposable candidate exec failed: {error}");
    }
    let cases = [
        "finish",
        "cancel",
        "busy",
        "journal-replaced",
        "source-replaced",
        "wrong-loaded",
        "wrong-candidate",
        "foreign-root",
        "abandoned",
    ];
    // A native failure may leave subsequent cases unrun. Allow exact
    // failed/unrun-only retries instead of repeating successful cases.
    let only = std::env::var("SVODE_TEST_HISTORICAL_CANDIDATE_ONLY").ok();
    if let Some(only) = &only {
        assert!(only.split(',').all(|case| cases.contains(&case)));
    }
    for case in cases {
        if only
            .as_ref()
            .is_some_and(|selection| !selection.split(',').any(|selected| selected == case))
        {
            continue;
        }
        // Outer owner cleans the nested temporary dirs after same-PID exec.
        let scratch = tempfile::tempdir().unwrap();
        let report = scratch.path().join("fixture-root");
        assert!(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--include-ignored"])
                .env(STAGE, &name)
                .env(CASE, case)
                .env(REPORT, &report)
                .env("TMPDIR", scratch.path())
                .status()
                .unwrap()
                .success(),
            "{case}"
        );
        if case == "abandoned" {
            use std::os::unix::ffi::OsStringExt;
            let layout = Layout::at(PathBuf::from(std::ffi::OsString::from_vec(
                fs::read(report).unwrap(),
            )));
            let transaction = layout.installation_lock().unwrap();
            let root = File::open(layout.root()).unwrap();
            let read = layout
                .prepare_historical_ordinary(&transaction, &root)
                .unwrap();
            let mut pending = read.pending().unwrap().clone();
            let previous = pending.previous.clone().unwrap();
            assert!(pending.phase == Phase::Booting);
            assert!(!read.recover_idle(&layout).unwrap());
            pending.fail(&interrupted_restart());
            let read = layout
                .prepare_historical_ordinary(&transaction, &root)
                .unwrap();
            assert!(read.pending() == Some(&pending));
            assert_eq!(runtime_id(read.current()).unwrap(), previous);
        }
        eprintln!("native inherited candidate case {case}: PASS");
    }
}
