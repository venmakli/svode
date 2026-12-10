use super::*;
use crate::project_runtime::{ProjectHost, ProjectRuntime};
use std::fs;
use std::os::windows::fs::{OpenOptionsExt, symlink_dir, symlink_file};
use std::path::{Path, PathBuf};
use svode_core::{index::IndexKey, project::registry, routines::storage::database_path};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE,
};

struct NoEffects;
impl ProjectHost for NoEffects {
    async fn repair_project(&self, _: &Path) {}
    async fn repair_scope(&self, _: &Path, _: &Path) {}
    async fn release_index_keys(&self, _: Vec<IndexKey>) {}
    async fn space_unready(&self, _: IndexKey) {}
    fn publish(&self, _: crate::signals::ProjectSignal) {}
    fn commit_creations(&self, _: &Path) {}
}

struct Fixture {
    // Drop the runtime and leases before removing their fixture directories.
    _runtime: ProjectRuntime,
    _lease: super::super::ProjectLease,
    owner: LocalOwner,
    host: RuntimeHost,
    config: PathBuf,
    binding: MarkerBinding,
    _root: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let config = base.join("cfg");
        let project = base.join("project");
        fs::create_dir_all(project.join(".svode")).unwrap();
        fs::write(project.join(".svode/config.json"), r#"{"name":"Fixture"}"#).unwrap();
        let host = RuntimeHost::open(&config).unwrap();
        let project_id = registry::register(&config, &project).unwrap();
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        // This is only an isolated test fixture initializer. Production
        // Windows first-open inventory including .owner files is not enabled.
        {
            let tx = owner.discovery_transaction(&host).unwrap();
            let ns = owner.checked_discovery_namespace(&host, &tx).unwrap();
            let anchor = ns.initialize_fresh().unwrap();
            owner
                .recheck_verified_discovery_namespace(&host, &tx, &ns, &anchor)
                .unwrap();
        }
        let lease = owner.claim_project(&project).unwrap();
        let runtime = ProjectRuntime::prepared_routines();
        runtime
            .open_claimed_project(&NoEffects, &project, lease.clone())
            .await
            .unwrap();
        runtime.await_index_tasks().await;
        runtime
            .routines()
            .prepare_verified_initial(&IndexKey::Root(project.clone()), &project)
            .await
            .unwrap();

        // The actual current DB incarnation is only fixture data here, not
        // a Windows verified discovery store/recovery API. Attribute access
        // does not contend with SQLite or open a second pool.
        let db_path = database_path(&project);
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&db_path)
            .unwrap();
        let (volume, id) = crate::local::platform::discovery::identity(&file, &db_path).unwrap();
        let info = crate::local::platform::discovery::attributes(&file).unwrap();
        let created = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
            | u64::from(info.ftCreationTime.dwLowDateTime);
        let database: DatabaseIncarnation = serde_json::from_value(serde_json::json!({
            "volume": volume, "fileId": id.to_le_bytes(), "created": created
        }))
        .unwrap();
        assert!(database.is_complete_for_discovery());
        drop(file);
        let [installation, ownership, project_key, space] = owner
            .physical_project_keys(&host, &lease, &project, &project)
            .unwrap();
        let binding = MarkerBinding {
            intent_id: Uuid::new_v4(),
            project_id,
            routine_id: "routine".into(),
            routine_run_id: "run".into(),
            owner: RoutineOwnerDescriptor {
                kind: RoutineOwnerKind::Project,
                space_id: "root".into(),
                owner_path: ".".into(),
            },
            runtime: RoutineExecutionOwner {
                machine_id: host.identity().machine.id,
                instance_id: host.identity().instance_id,
            },
            action: RoutineActionType::RunAgent,
            execution_scope_id: Some(Uuid::new_v4()),
            property_owner_boot_witness: None,
            physical: RoutinePhysicalBootBinding::new(installation, ownership, project_key, space)
                .unwrap(),
            database,
        };
        Self {
            _runtime: runtime,
            _lease: lease,
            owner,
            host,
            config,
            binding,
            _root: root,
        }
    }

    fn path(&self) -> PathBuf {
        self.config
            .join(".rt")
            .join(marker_name(self.binding.intent_id).to_str().unwrap())
    }

    fn anchor_path(&self) -> PathBuf {
        self.config.join(continuity::ANCHOR_NAME.to_str().unwrap())
    }

    fn transaction(&self) -> LockedFile {
        self.owner.discovery_transaction(&self.host).unwrap()
    }

    fn namespace(&self, tx: &LockedFile) -> Namespace {
        self.owner
            .checked_discovery_namespace(&self.host, tx)
            .unwrap()
    }

    fn persist(&self) -> RoutineDiscoveryMarker {
        let tx = self.transaction();
        let ns = self.namespace(&tx);
        let (marker, anchor) = ns.persist(self.binding.clone()).unwrap();
        self.owner
            .recheck_verified_discovery_namespace(&self.host, &tx, &ns, &anchor)
            .unwrap();
        marker
    }

    fn refuses(&self) {
        let tx = self.transaction();
        let ns = self.namespace(&tx);
        assert!(ns.verify_continuity().is_err());
        assert!(ns.persist(self.binding.clone()).is_err());
        assert!(ns.initialize_fresh().is_err());
    }
}

#[tokio::test]
async fn windows_discovery_storage_exact_marker_retry_anchor_and_handle_unlink() {
    let f = Fixture::new().await;
    let marker = f.persist();
    let bytes = fs::read(f.path()).unwrap();
    let anchor_bytes = fs::read(f.anchor_path()).unwrap();
    assert!(marker.0 == f.persist().0);
    assert_eq!(fs::read(f.path()).unwrap(), bytes);
    assert_eq!(fs::read(f.anchor_path()).unwrap(), anchor_bytes);
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        value["file"]["windowsFileId"]
            .as_array()
            .is_some_and(|id| id.len() == 16)
    );
    assert!(value["file"].get("inode").is_none());

    let tx = f.transaction();
    let ns = f.namespace(&tx);
    let inventory = ns.verify_continuity().unwrap();
    assert_eq!(inventory.markers.len(), 1);
    assert!(inventory.markers[0].0 == marker.0);
    let mut conflicting = f.binding.clone();
    conflicting.routine_run_id = "different".into();
    assert!(ns.persist(conflicting).is_err());
    assert_eq!(fs::read(f.anchor_path()).unwrap(), anchor_bytes);
    let name = marker_name(f.binding.intent_id);
    let (record, observed) = ns.read(&name, false).unwrap();
    let before = snapshot(&observed).unwrap();
    // Positive removal of the observed file and then seal the same anchor,
    // no Windows recovery/settlement/dispatch caller is enabled by this test.
    let after = ns
        .unlink_observed(&inventory.anchor, &name, &record, &observed, &before)
        .unwrap();
    assert_eq!(snapshot(&observed).unwrap().nlink(), 0);
    assert!(!f.path().exists());
    assert!(ns.verify_continuity().unwrap().markers.is_empty());
    inventory.anchor.same_incarnation(&after).unwrap();
    f.owner
        .recheck_verified_discovery_namespace(&f.host, &tx, &ns, &after)
        .unwrap();
}

#[tokio::test]
async fn windows_discovery_storage_refuses_torn_missing_hardlinked_or_replaced_markers() {
    for mode in [
        "torn",
        "missing",
        "link",
        "replacement",
        "foreign",
        "byte-drift",
    ] {
        let f = Fixture::new().await;
        f.persist();
        let before = fs::read(f.anchor_path()).unwrap();
        let bytes = fs::read(f.path()).unwrap();
        match mode {
            "torn" => fs::write(f.path(), b"partial").unwrap(),
            "missing" => fs::remove_file(f.path()).unwrap(),
            "link" => fs::hard_link(f.path(), f.config.join(".rt/unrelated")).unwrap(),
            "replacement" => {
                fs::rename(f.path(), f.config.join(".rt/original")).unwrap();
                // Even a fresh correctly private file cannot carry the old
                // persisted file incarnation into the copied bytes.
                let tx = f.transaction();
                let ns = f.namespace(&tx);
                let mut replacement = ns
                    .open_entry(&marker_name(f.binding.intent_id), EntryAccess::Create)
                    .unwrap();
                replacement.write_all(&bytes).unwrap();
            }
            "foreign" | "byte-drift" => {
                let mut record: MarkerRecord = serde_json::from_slice(&bytes).unwrap();
                if mode == "foreign" {
                    record.binding.runtime.machine_id = Uuid::new_v4();
                } else {
                    record.binding.routine_run_id = "other".into();
                }
                fs::write(f.path(), encode(&record).unwrap()).unwrap();
            }
            _ => unreachable!(),
        }
        f.refuses();
        assert_eq!(fs::read(f.anchor_path()).unwrap(), before, "{mode}");
    }
}

#[tokio::test]
async fn windows_discovery_storage_refuses_lost_torn_linked_and_replaced_anchor() {
    for mode in ["missing", "torn", "link", "copy", "stale-empty", "foreign"] {
        let f = Fixture::new().await;
        let empty = fs::read(f.anchor_path()).unwrap();
        f.persist();
        let bytes = fs::read(f.anchor_path()).unwrap();
        match mode {
            "missing" => fs::remove_file(f.anchor_path()).unwrap(),
            "torn" => fs::write(f.anchor_path(), b"partial").unwrap(),
            "link" => fs::hard_link(f.anchor_path(), f.config.join("other")).unwrap(),
            "copy" => {
                fs::rename(f.anchor_path(), f.config.join("original-anchor")).unwrap();
                let tx = f.transaction();
                let ns = f.namespace(&tx);
                let mut replacement = ns
                    .installation_root
                    .open_entry(continuity::ANCHOR_NAME, EntryAccess::Create)
                    .unwrap();
                replacement.write_all(&bytes).unwrap();
            }
            "stale-empty" => fs::write(f.anchor_path(), empty).unwrap(),
            "foreign" => {
                let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                value["binding"]["machine"] = serde_json::json!(Uuid::new_v4());
                fs::write(f.anchor_path(), serde_json::to_vec(&value).unwrap()).unwrap();
            }
            _ => unreachable!(),
        }
        let retained = fs::read(f.anchor_path()).ok();
        f.refuses();
        assert_eq!(fs::read(f.anchor_path()).ok(), retained, "{mode}");
    }
}

#[tokio::test]
async fn windows_discovery_storage_refuses_case_alias_unknown_names_insecure_file_and_incomplete_change()
 {
    for mode in [
        "case",
        "unknown",
        "private-acl",
        "unanchored",
        "anchor-case",
    ] {
        let f = Fixture::new().await;
        match mode {
            "case" => {
                f.persist();
                let parked = f.config.join(".rt/parked");
                fs::rename(f.path(), &parked).unwrap();
                fs::rename(
                    parked,
                    f.config.join(".rt").join(
                        f.path()
                            .file_name()
                            .unwrap()
                            .to_str()
                            .unwrap()
                            .to_ascii_uppercase(),
                    ),
                )
                .unwrap();
            }
            "unknown" => fs::write(
                f.config.join(".rt/routine-discovery-v2-unknown"),
                b"unknown",
            )
            .unwrap(),
            "private-acl" => {
                f.persist();
                let bytes = fs::read(f.path()).unwrap();
                // Keep the canonical content and file identity, but remove
                // the explicit protected-ACL property.
                assert!(
                    std::process::Command::new("icacls")
                        .arg(f.path())
                        .args(["/inheritance:e"])
                        .status()
                        .unwrap()
                        .success()
                );
                assert_eq!(fs::read(f.path()).unwrap(), bytes);
            }
            "unanchored" => {
                let tx = f.transaction();
                let ns = f.namespace(&tx);
                ns.persist_marker(f.binding.clone(), false).unwrap();
                assert!(ns.read(&marker_name(f.binding.intent_id), false).is_ok());
                // Deliberate interruption before sealing the anchor.
            }
            "anchor-case" => {
                let parked = f.config.join("parked");
                fs::rename(f.anchor_path(), &parked).unwrap();
                fs::rename(parked, f.config.join("ROUTINE-DISCOVERY-INTEGRITY-V1")).unwrap();
            }
            _ => unreachable!(),
        }
        f.refuses();
    }
}

#[tokio::test]
async fn windows_discovery_storage_holds_exact_directories_and_refuses_foreign_acl() {
    let f = Fixture::new().await;
    f.persist();
    let tx = f.transaction();
    let ns = f.namespace(&tx);
    let parent = f.config.parent().unwrap();
    for path in [f.config.join(".rt"), f.config.clone(), parent.to_path_buf()] {
        let renamed = path.with_extension("renamed");
        assert!(fs::rename(&path, &renamed).is_err());
        assert!(path.exists());
    }
    let other = parent.join("other");
    fs::create_dir(&other).unwrap();
    assert!(
        DiscoveryDirectory::open(&other, ns.installation, ns.held.principal.clone(), false)
            .is_err()
    );
    assert!(ns.verify_continuity().is_ok());

    // A safe allow ACE for a foreign principal is still not the accepted
    // ordinary configuration-root ACL. Change only the disposable fixture.
    assert!(
        std::process::Command::new("icacls")
            .arg(&f.config)
            .args(["/grant", "*S-1-1-0:(RX)"])
            .status()
            .unwrap()
            .success()
    );
    assert!(ns.verify_continuity().is_err());
    assert!(f.owner.checked_discovery_namespace(&f.host, &tx).is_err());
}

// NTFS directory junctions do not require the symbolic-link privilege.
// Only a fresh owned fixture name/target is passed to mklink; cleanup calls
// RemoveDirectory on the junction itself, never recursive target removal.
struct Junction(PathBuf);
impl Junction {
    fn create(path: &Path, target: &Path) -> Self {
        use std::os::windows::{fs::MetadataExt, process::CommandExt};

        fn ordinary_path(path: &Path) -> &str {
            let path = path.to_str().unwrap();
            path.strip_prefix(r"\\?\").unwrap_or(path)
        }

        assert!(!path.exists());
        assert!(target.is_dir());
        let junction = Self(path.to_path_buf());
        assert!(
            std::process::Command::new("cmd.exe")
                .args(["/D", "/V:OFF", "/C"])
                .raw_arg(r#"mklink /J "%SVODE_TEST_JUNCTION%" "%SVODE_TEST_TARGET%""#)
                .env("SVODE_TEST_JUNCTION", ordinary_path(path))
                .env("SVODE_TEST_TARGET", ordinary_path(target))
                .status()
                .unwrap()
                .success()
        );
        assert_ne!(
            fs::symlink_metadata(path).unwrap().file_attributes()
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
            0
        );
        junction
    }
}

impl Drop for Junction {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir(&self.0) {
            assert!(error.kind() == io::ErrorKind::NotFound || std::thread::panicking());
        }
    }
}

#[tokio::test]
async fn windows_discovery_storage_refuses_native_ntfs_directory_junctions() {
    let f = Fixture::new().await;
    f.persist();
    {
        let alias = f.config.parent().unwrap().join("root-junction");
        let _junction = Junction::create(&alias, &f.config);
        let tx = f.transaction();
        let ns = f.namespace(&tx);
        let principal = &ns.held.principal;
        assert!(
            DiscoveryDirectory::open(&alias, ns.installation, principal.clone(), false).is_err()
        );
        assert!(
            DiscoveryDirectory::open(&alias.join(".rt"), ns.identity, principal.clone(), true)
                .is_err()
        );
        assert!(ns.verify_continuity().is_ok());
    }

    let target = f.config.parent().unwrap().join("junction-target");
    fs::create_dir(&target).unwrap();
    let sentinel = target.join("untouched");
    fs::write(&sentinel, b"fixture target").unwrap();
    // Both reserved file paths must refuse even a junction whose target is
    // safe, locally owned and otherwise unrelated to the inventory.
    for path in [f.path(), f.anchor_path()] {
        // Park outside the reserved prefix so refusal is due to the actual
        // junction at the canonical name.
        let original = path.with_file_name("parked-original");
        let bytes = fs::read(&path).unwrap();
        fs::rename(&path, &original).unwrap();
        {
            let _junction = Junction::create(&path, &target);
            f.refuses();
            assert_eq!(fs::read(&sentinel).unwrap(), b"fixture target");
        }
        assert!(!path.exists());
        fs::rename(&original, &path).unwrap();
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
    let tx = f.transaction();
    assert!(f.namespace(&tx).verify_continuity().is_ok());
}

// Some ordinary Windows machines do not allow creating symlinks. The
// reparse test is separate and ignored unless the native fixture account
// capability has been established; no setting change/elevation fallback.
#[tokio::test]
#[ignore = "requires native Windows symlink creation capability in the isolated fixture account"]
async fn windows_discovery_storage_refuses_reparse_marker_anchor_and_root() {
    let f = Fixture::new().await;
    f.persist();
    let original = f.config.join(".rt/original");
    fs::rename(f.path(), &original).unwrap();
    symlink_file(&original, f.path()).unwrap();
    f.refuses();
    fs::remove_file(f.path()).unwrap();
    fs::rename(original, f.path()).unwrap();
    let original = f.config.join("original-anchor");
    fs::rename(f.anchor_path(), &original).unwrap();
    symlink_file(&original, f.anchor_path()).unwrap();
    f.refuses();
    let alias = f.config.parent().unwrap().join("root-alias");
    symlink_dir(&f.config, &alias).unwrap();
    let tx = f.transaction();
    let ns = f.namespace(&tx);
    assert!(
        DiscoveryDirectory::open(&alias, ns.installation, ns.held.principal.clone(), false)
            .is_err()
    );
}
