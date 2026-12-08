//! Actual archive authoring using the same native historical transaction.

use super::*;

fn isolated(name: &str) -> bool {
    child_at(module_path!(), name)
}

pub(super) fn archive_source(fixture: &Bootstrap) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(dir.path().join("bin")).unwrap();
    layout::fill_runtime(
        dir.path(),
        &fixture.bin,
        &fixture.payload,
        false,
        layout::RuntimeDirectoryMode::Owned,
    )
    .unwrap();
    dir
}

pub(super) fn install_prior_standalone(
    fixture: &Bootstrap,
    active: bool,
    version: &str,
) -> Runtime {
    let standby = ordinary_image(fixture, RuntimeKind::Standalone, version, b"old standby");
    fixture.layout.set_standalone(&standby).unwrap();
    if active {
        fixture.layout.activate(&standby).unwrap();
        install_fixture_launchers(fixture, &standby);
    }
    standby
}

fn author(
    fixture: &Bootstrap,
    archive: &Path,
    version: &str,
) -> Result<Option<Runtime>, InstallError> {
    let transaction = fixture.layout.installation_lock()?;
    let root = File::open(fixture.layout.root()).unwrap();
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)?;
    let prepared = read.author_standalone_candidate(&fixture.layout, archive, version)?;
    prepared.recheck(&fixture.layout)?;
    assert_eq!(
        prepared.observation().lineage(),
        completed_record(fixture)
            .migration_lineage_sha256
            .as_deref()
            .unwrap()
    );
    if let Some(candidate) = prepared.authored() {
        assert_ne!(prepared.observation().current().dir, candidate.dir);
        assert!(
            prepared
                .observation()
                .standalone()
                .is_none_or(|standby| standby.dir != candidate.dir)
        );
        assert_eq!(
            prepared
                .observation()
                .runtime(runtime_id(candidate).unwrap())
                .unwrap()
                .dir,
            candidate.dir
        );
        assert_eq!(
            candidate.record.legacy_lineage_sha256.as_deref(),
            Some(prepared.observation().lineage())
        );
    }
    Ok(prepared.authored().cloned())
}

#[derive(PartialEq, Eq, Debug)]
pub(super) struct UnchangedSelection {
    root: crate::ObservedIdentity,
    current: crate::ObservedIdentity,
    standby: Option<crate::ObservedIdentity>,
    receipt: (Vec<u8>, crate::ObservedIdentity),
    pending: Option<(Vec<u8>, crate::ObservedIdentity)>,
    launchers: String,
    retired: String,
}

impl UnchangedSelection {
    pub(super) fn observe(fixture: &Bootstrap) -> Self {
        let standby = fixture.layout.root().join(layout::STANDALONE);
        Self {
            root: identity(fixture.layout.root()),
            current: identity(&fixture.layout.root().join(layout::CURRENT)),
            standby: standby.exists().then(|| identity(&standby)),
            receipt: snapshot(&completed(fixture)),
            pending: fixture
                .journal()
                .exists()
                .then(|| snapshot(&fixture.journal())),
            launchers: crate::legacy_retirement::historical_tree_fingerprint(
                &fixture.layout.root().join("bin"),
            )
            .unwrap(),
            retired: crate::legacy_retirement::historical_tree_fingerprint(
                &fixture.layout.root().join(".legacy-retired"),
            )
            .unwrap(),
        }
    }

    pub(super) fn assert_same_except_journal(&self, fixture: &Bootstrap) {
        let observed = Self::observe(fixture);
        // Pending's exact replace changes root timestamps, not its
        // physical owner or either selection/retained evidence.
        assert_eq!(
            (
                observed.root.device,
                observed.root.inode,
                observed.root.uid,
                observed.root.gid,
                observed.root.mode
            ),
            (
                self.root.device,
                self.root.inode,
                self.root.uid,
                self.root.gid,
                self.root.mode
            ),
        );
        assert_eq!(observed.current, self.current);
        assert_eq!(observed.standby, self.standby);
        assert_eq!(observed.receipt, self.receipt);
        assert_eq!(observed.launchers, self.launchers);
        assert_eq!(observed.retired, self.retired);
    }

    pub(super) fn assert_same_except_standby(&self, fixture: &Bootstrap) {
        let observed = Self::observe(fixture);
        assert_eq!(
            (
                observed.root.device,
                observed.root.inode,
                observed.root.uid,
                observed.root.gid,
                observed.root.mode
            ),
            (
                self.root.device,
                self.root.inode,
                self.root.uid,
                self.root.gid,
                self.root.mode
            ),
        );
        assert_eq!(observed.current, self.current);
        assert_eq!(observed.pending, self.pending);
        assert_eq!(observed.receipt, self.receipt);
        assert_eq!(observed.launchers, self.launchers);
        assert_eq!(observed.retired, self.retired);
    }

    pub(super) fn assert_same_except_standby_and_journal(&self, fixture: &Bootstrap) {
        let observed = Self::observe(fixture);
        assert_eq!(
            (
                observed.root.device,
                observed.root.inode,
                observed.root.uid,
                observed.root.gid,
                observed.root.mode
            ),
            (
                self.root.device,
                self.root.inode,
                self.root.uid,
                self.root.gid,
                self.root.mode
            ),
        );
        assert_eq!(observed.current, self.current);
        assert_eq!(observed.receipt, self.receipt);
        assert_eq!(observed.launchers, self.launchers);
        assert_eq!(observed.retired, self.retired);
    }
}

#[test]
fn historical_standalone_author_actual_active_and_inactive_owned_candidate_only() {
    if !isolated("historical_standalone_author_actual_active_and_inactive_owned_candidate_only") {
        return;
    }
    for active in [true, false] {
        let fixture = historical_ordinary_fixture();
        let archive = archive_source(&fixture);
        // The installed Desktop version is 0.0.12; local standby's own
        // kind/version decides its downgrade policy, not Desktop's version.
        let standby = install_prior_standalone(&fixture, active, "0.0.10");
        let prior = fixture.layout.active().unwrap();
        let before = UnchangedSelection::observe(&fixture);
        let prior_runtimes = runtime_fingerprints(&fixture);
        let image = crate::image::digest(
            &archive.path().join("bin"),
            &archive.path().join(crate::PAYLOAD),
        )
        .unwrap();
        let live = File::open(fixture.layout.root()).unwrap();
        live.lock_shared().unwrap();
        assert!(fixture.layout.try_idle_installation().unwrap().is_none());
        let candidate = author(&fixture, archive.path(), "0.0.11").unwrap().unwrap();
        assert!(fixture.layout.try_idle_installation().unwrap().is_none());
        assert_eq!(candidate.record.kind, RuntimeKind::Standalone);
        assert_eq!(candidate.record.version, "0.0.11");
        assert!(candidate.record.binaries.is_none());
        assert_eq!(candidate.record.ssh_bridge, BUNDLE_HAS_SSH_BRIDGE);
        assert_eq!(candidate.image_sha256.as_deref(), Some(image.as_str()));
        assert_eq!(mode(&candidate.dir.join(layout::RECORD)), 0o600);
        assert_eq!(mode(&candidate.dir) & 0o022, 0);
        assert_eq!(mode(&candidate.dir.join("bin")) & 0o022, 0);
        crate::image::verify_unpublished_candidate(&candidate.dir).unwrap();
        candidate.verify_image().unwrap();
        assert_eq!(
            fs::read(candidate.binary(crate::SERVER_BINARY)).unwrap(),
            fs::read(archive.path().join("bin").join(crate::SERVER_BINARY)).unwrap()
        );
        let mut after = runtime_fingerprints(&fixture);
        assert!(after.remove(&candidate.dir).is_some());
        assert_eq!(after, prior_runtimes);
        assert_eq!(UnchangedSelection::observe(&fixture), before);
        drop(live);
        assert_prepared_ordinary(&fixture, &prior, Some(&standby), None);
        let untouched = installation_fingerprint(&fixture);
        // Public routes are still the ordinary guarded routes, not the
        // opaque historical author. Neither local nor delivered can use it.
        assert!(crate::install_standalone(&fixture.layout, archive.path(), "0.0.11").is_err());
        assert!(crate::install_delivered(&fixture.layout, archive.path(), "0.0.11").is_err());
        assert!(
            crate::install_delivered_with_consent(
                &fixture.layout,
                archive.path(),
                "0.0.11",
                &"a".repeat(64)
            )
            .is_err()
        );
        assert_eq!(installation_fingerprint(&fixture), untouched);
        assert_denied(&fixture);
    }
}

#[test]
fn historical_standalone_author_no_standby_is_exact_noop() {
    if !isolated("historical_standalone_author_no_standby_is_exact_noop") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let archive = archive_source(&fixture);
    let prior = fixture.layout.active().unwrap();
    let before = installation_fingerprint(&fixture);
    assert!(author(&fixture, archive.path(), "0.0.9").unwrap().is_none());
    assert_eq!(installation_fingerprint(&fixture), before);
    assert_prepared_ordinary(&fixture, &prior, None, None);
    assert_denied(&fixture);
}

#[test]
fn historical_standalone_author_original_version_owner_and_pending_rules() {
    if !isolated("historical_standalone_author_original_version_owner_and_pending_rules") {
        return;
    }
    // Desktop active: an applicable Desktop update wins; a Failed one
    // is retained and does not supply a version or ownership veto.
    let fixture = historical_ordinary_fixture();
    let archive = archive_source(&fixture);
    let standby = install_prior_standalone(&fixture, false, "0.0.20");
    let (prior, _, pending) = pending_fixture(&fixture, Phase::Waiting, "0.0.30");
    for (phase, code) in [
        (Phase::Waiting, "INSTALL_OWNER_CHANGED"),
        (Phase::Retiring, "INSTALL_UPDATE_IN_PROGRESS"),
        (Phase::Booting, "INSTALL_UPDATE_IN_PROGRESS"),
    ] {
        write_ordinary_fixture_pending(
            &fixture,
            &Pending {
                phase,
                ..pending.clone()
            },
        );
        let before = installation_fingerprint(&fixture);
        assert_eq!(
            author(&fixture, archive.path(), "0.0.21").unwrap_err().code,
            code
        );
        assert_eq!(installation_fingerprint(&fixture), before);
    }
    let failed = Pending {
        phase: Phase::Failed,
        error: Some("original failed attempt".into()),
        ..pending
    };
    write_ordinary_fixture_pending(&fixture, &failed);
    let before = installation_fingerprint(&fixture);
    assert_eq!(
        author(&fixture, archive.path(), "0.0.19").unwrap_err().code,
        "INSTALL_DOWNGRADE"
    );
    assert_eq!(
        author(&fixture, archive.path(), "invalid")
            .unwrap_err()
            .code,
        "INVALID_RUNTIME"
    );
    assert_eq!(installation_fingerprint(&fixture), before);
    let before_selection = UnchangedSelection::observe(&fixture);
    assert!(
        author(&fixture, archive.path(), "0.0.20")
            .unwrap()
            .is_some()
    );
    assert_eq!(UnchangedSelection::observe(&fixture), before_selection);
    assert_prepared_ordinary(&fixture, &prior, Some(&standby), Some(&failed));
    assert_denied(&fixture);

    // Standalone active: the same existing version owner compares both
    // active and applicable Standalone Pending, not a failed candidate.
    let fixture = historical_ordinary_fixture();
    let archive = archive_source(&fixture);
    let (prior, _, pending, _) = historical_standalone_pending(&fixture, Phase::Waiting, true);
    let before = installation_fingerprint(&fixture);
    for version in ["0.0.12", "0.0.13"] {
        assert_eq!(
            author(&fixture, archive.path(), version).unwrap_err().code,
            "INSTALL_DOWNGRADE"
        );
    }
    assert_eq!(installation_fingerprint(&fixture), before);
    let before_selection = UnchangedSelection::observe(&fixture);
    // Equal version remains permitted by ordinary authoring, and existing
    // Pending is not replaced in this leaf.
    assert!(
        author(&fixture, archive.path(), "0.0.14")
            .unwrap()
            .is_some()
    );
    assert_eq!(UnchangedSelection::observe(&fixture), before_selection);
    assert_prepared_ordinary(&fixture, &prior, Some(&prior), Some(&pending));
    let failed = Pending {
        phase: Phase::Failed,
        error: Some("old failed attempt".into()),
        ..pending
    };
    write_ordinary_fixture_pending(&fixture, &failed);
    let before_selection = UnchangedSelection::observe(&fixture);
    assert!(
        author(&fixture, archive.path(), "0.0.13")
            .unwrap()
            .is_some()
    );
    assert_eq!(UnchangedSelection::observe(&fixture), before_selection);
    assert_prepared_ordinary(&fixture, &prior, Some(&prior), Some(&failed));
    assert_denied(&fixture);
}

#[test]
fn historical_standalone_author_bad_source_and_stale_cut_before_copy() {
    if !isolated("historical_standalone_author_bad_source_and_stale_cut_before_copy") {
        return;
    }
    let fixture = historical_ordinary_fixture();
    let archive = archive_source(&fixture);
    install_prior_standalone(&fixture, false, "0.0.11");
    let path = archive.path().join("bin").join(crate::SERVER_BINARY);
    let moved = archive.path().join("moved-server");
    let before = installation_fingerprint(&fixture);
    fs::rename(&path, &moved).unwrap();
    assert!(author(&fixture, archive.path(), "0.0.12").is_err());
    symlink(&moved, &path).unwrap();
    assert!(author(&fixture, archive.path(), "0.0.12").is_err());
    fs::remove_file(&path).unwrap();
    fs::rename(&moved, &path).unwrap();
    assert!(author(&fixture, Path::new("."), "0.0.12").is_err());
    assert_eq!(installation_fingerprint(&fixture), before);

    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let read = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    // Same logical current target, replaced physical selector: a fresh
    // observation is valid but the borrowed cut is no longer exact.
    fixture
        .layout
        .activate(&fixture.layout.active().unwrap())
        .unwrap();
    fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap();
    let changed = installation_fingerprint(&fixture);
    assert!(
        read.author_standalone_candidate(&fixture.layout, archive.path(), "0.0.12")
            .is_err()
    );
    assert_eq!(installation_fingerprint(&fixture), changed);
}

#[test]
fn historical_standalone_author_rechecks_real_copy_source_and_exact_cut() {
    if !isolated("historical_standalone_author_rechecks_real_copy_source_and_exact_cut") {
        return;
    }
    for change in ["source", "standby", "candidate"] {
        let fixture = historical_ordinary_fixture();
        let archive = archive_source(&fixture);
        let standby = install_prior_standalone(&fixture, false, "0.0.11");
        let before = UnchangedSelection::observe(&fixture);
        let prior = runtime_fingerprints(&fixture);
        let transaction = fixture.layout.installation_lock().unwrap();
        let root = File::open(fixture.layout.root()).unwrap();
        let read = fixture
            .layout
            .prepare_historical_ordinary(&transaction, &root)
            .unwrap();
        let mut copied = None;
        let result = read.author_standalone_candidate_with_interruption(
            &fixture.layout,
            archive.path(),
            "0.0.12",
            |candidate| {
                candidate.verify_image().unwrap();
                copied = Some(candidate.dir.clone());
                match change {
                    "source" => fs::write(
                        archive.path().join("bin").join(crate::SERVER_BINARY),
                        b"changed source",
                    )
                    .unwrap(),
                    "standby" => fixture.layout.set_standalone(&standby).unwrap(),
                    "candidate" => fs::write(
                        candidate.binary(crate::SERVER_BINARY),
                        b"changed immutable candidate",
                    )
                    .unwrap(),
                    _ => unreachable!(),
                }
            },
        );
        assert!(result.is_err(), "{change}");
        let copied = copied.expect("actual candidate created");
        let mut after = runtime_fingerprints(&fixture);
        assert!(after.remove(&copied).is_some()); // not silently adopted or GC'd
        assert_eq!(after, prior);
        let observed = UnchangedSelection::observe(&fixture);
        if change == "standby" {
            assert_ne!(observed.standby, before.standby);
            assert_eq!(
                observed,
                UnchangedSelection {
                    root: observed.root.clone(),
                    standby: observed.standby.clone(),
                    ..before
                }
            );
        } else {
            assert_eq!(observed, before);
        }
        drop((transaction, root));
        assert_denied(&fixture);
    }

    let fixture = historical_ordinary_fixture();
    let archive = archive_source(&fixture);
    install_prior_standalone(&fixture, true, "0.0.11");
    let transaction = fixture.layout.installation_lock().unwrap();
    let root = File::open(fixture.layout.root()).unwrap();
    let prepared = fixture
        .layout
        .prepare_historical_ordinary(&transaction, &root)
        .unwrap()
        .author_standalone_candidate(&fixture.layout, archive.path(), "0.0.12")
        .unwrap();
    prepared.recheck(&fixture.layout).unwrap();
    fs::write(
        archive.path().join("bin").join(crate::SERVER_BINARY),
        b"changed source after handoff",
    )
    .unwrap();
    let before = installation_fingerprint(&fixture);
    assert!(prepared.recheck(&fixture.layout).is_err());
    assert_eq!(installation_fingerprint(&fixture), before);
}
