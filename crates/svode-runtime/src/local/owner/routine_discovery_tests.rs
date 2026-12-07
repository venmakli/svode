use super::*;
use crate::project_runtime::ProjectHost;
use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use svode_core::{
    index::IndexKey,
    project::registry,
    routines::{
        model::{
            CollectionEvent, RoutineAction, RoutineActionTarget, RoutineDefinition,
            RoutineExecutionTrigger, RoutineRunAdmission, RoutineRunInitiator, RoutineTrigger,
        },
        operational::read_run_by_id,
    },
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
    root: tempfile::TempDir,
    config: PathBuf,
    project: PathBuf,
    project_id: String,
    host: RuntimeHost,
    owner: LocalOwner,
    lease: ProjectLease,
    runtime: ProjectRuntime,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("rd-")
            .tempdir_in("/tmp")
            .unwrap();
        let base = root.path().canonicalize().unwrap();
        let config = base.join("cfg");
        let project = base.join("project");
        fs::create_dir_all(project.join("child/.svode")).unwrap();
        fs::create_dir_all(project.join(".svode")).unwrap();
        fs::write(
            project.join(".svode/config.json"),
            r#"{"name":"Project","spaces":[{"id":"child","path":"child"}]}"#,
        )
        .unwrap();
        fs::write(
            project.join("child/.svode/config.json"),
            r#"{"name":"Child"}"#,
        )
        .unwrap();
        let host = RuntimeHost::open(&config).unwrap();
        let project_id = registry::register(&config, &project).unwrap();
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let lease = owner.claim_project(&project).unwrap();
        let runtime = ProjectRuntime::prepared_routines();
        runtime
            .open_claimed_project(&NoEffects, &project, lease.clone())
            .await
            .unwrap();
        runtime.await_index_tasks().await;
        // The actual prepared host's single verified owner, including
        // both per-Space stores (never a second SQLite pool for discovery).
        for (key, dir) in [
            (IndexKey::Root(project.clone()), project.clone()),
            (
                IndexKey::Space {
                    project: project.clone(),
                    space_id: "child".into(),
                },
                project.join("child"),
            ),
        ] {
            runtime
                .routines()
                .prepare_verified_initial(&key, &dir)
                .await
                .unwrap();
        }
        Self {
            root,
            config,
            project,
            project_id,
            host,
            owner,
            lease,
            runtime,
        }
    }

    fn admission(&self, child: bool, scoped: bool) -> RoutineRunAdmission {
        let mut admission = RoutineRunAdmission {
            project_id: self.project_id.clone(),
            owner: RoutineOwnerDescriptor {
                kind: if child {
                    RoutineOwnerKind::Space
                } else {
                    RoutineOwnerKind::Project
                },
                space_id: if child { "child" } else { "root" }.into(),
                owner_path: ".".into(),
            },
            executor: RoutineExecutionAgent::Agent {
                actor_id: "actor".into(),
                agent: Some("scripted".into()),
            },
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit {
                caller: self.host.identity().owner(),
            },
            runtime: RoutineExecutionOwner {
                machine_id: self.host.identity().machine.id,
                instance_id: self.host.identity().instance_id,
            },
            boot_witness: None,
            execution_scope_id: scoped.then(Uuid::new_v4),
        };
        if !scoped {
            admission.executor = RoutineExecutionAgent::Runtime;
            admission.trigger = RoutineExecutionTrigger::Event {
                event: CollectionEvent::ItemCreated,
                entry_path: "Item.md".into(),
            };
            admission.initiator = RoutineRunInitiator::Automatic {
                participant_id: self.host.identity().owner().participant_id,
            };
        }
        admission
    }

    async fn prepare(
        &self,
        intent: &RoutineDiscoveryIntent,
        run_id: &str,
        admission: &RoutineRunAdmission,
    ) -> Result<RoutineDiscoveryMarker, RoutineDiscoveryError> {
        let mut definition = RoutineDefinition {
            name: Some("Routine".into()),
            description: None,
            enabled: Some(true),
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "actor".into(),
            },
            body: "Fixture".into(),
        };
        if matches!(admission.executor, RoutineExecutionAgent::Runtime) {
            definition.trigger = RoutineTrigger::Event {
                event: CollectionEvent::ItemCreated,
                match_: None,
            };
            definition.action = RoutineAction::UpdateProperties {
                target: RoutineActionTarget::TriggerItem,
                set: std::collections::BTreeMap::new(),
            };
        }
        self.owner
            .prepare_routine_discovery(
                &self.host,
                &self.lease,
                &self.runtime,
                intent,
                &NewAdmittedRoutineRun {
                    routine_run_id: run_id,
                    routine_id: "routine",
                    definition_fingerprint: "fixture",
                    definition: &definition,
                    admission,
                    operation_key: None,
                    launch_id: admission.execution_scope_id.map(|_| "fixture-launch"),
                    accepted_at: chrono::Utc::now(),
                },
            )
            .await
    }

    fn path(&self, intent: &RoutineDiscoveryIntent) -> PathBuf {
        self.config
            .join(".rt")
            .join(format!("{PREFIX}{}", intent.id()))
    }

    fn inventory(&self) -> Result<Vec<RoutineDiscoveryMarker>, RoutineDiscoveryError> {
        self.owner.routine_discovery_inventory(&self.host)
    }
}

#[tokio::test]
async fn discovery_marker_tracks_original_stores_after_registration_and_owner_loss() {
    let f = Fixture::new().await;
    let agent = RoutineDiscoveryIntent::generate();
    let property = RoutineDiscoveryIntent::generate();
    let admitted = f.admission(false, true);
    let runtime_action = f.admission(true, false);
    let first = f.prepare(&agent, "run-a", &admitted).await.unwrap();
    let child = f
        .prepare(&property, "run-b", &runtime_action)
        .await
        .unwrap();
    assert_eq!(first.execution_scope_id(), admitted.execution_scope_id);
    assert_eq!(child.execution_scope_id(), None);
    assert_eq!(first.owner().space_id, "root");
    assert_eq!(child.owner().space_id, "child");
    assert!(first.database_incarnation() != child.database_incarnation());
    let bytes = fs::read(f.path(&agent)).unwrap();
    let repeated = f.prepare(&agent, "run-a", &admitted).await.unwrap();
    assert!(first.0 == repeated.0);
    assert!(f.prepare(&agent, "run-different", &admitted).await.is_err());
    assert_eq!(fs::read(f.path(&agent)).unwrap(), bytes);
    assert_eq!(f.inventory().unwrap().len(), 2);
    let pool = f
        .runtime
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    // A completed discovery record is still only evidence of intent.
    assert!(read_run_by_id(&pool, "run-a").await.unwrap().is_none());
    f.runtime.close_project(&NoEffects, &f.project, false).await;

    let Fixture {
        root,
        config,
        project,
        host,
        owner,
        lease,
        runtime,
        ..
    } = f;
    drop((runtime, owner, lease, host));
    fs::rename(project.join("child"), project.join("retired-child")).unwrap();
    fs::write(project.join(".svode/config.json"), r#"{"name":"Project"}"#).unwrap();
    let next = RuntimeHost::open(&config).unwrap();
    assert_ne!(next.identity().instance_id, admitted.runtime.instance_id);
    let replacement = LocalOwner::elect_for_test(&next).unwrap();
    let prior = replacement.routine_discovery_inventory(&next).unwrap();
    assert_eq!(prior.len(), 2);
    let child_read = prior
        .iter()
        .find(|marker| marker.intent_id() == property.id())
        .unwrap();
    assert!(child_read.0 == child.0);
    assert_eq!(child_read.runtime(), runtime_action.runtime);
    assert_eq!(child_read.project_id(), admitted.project_id);
    assert_eq!(child_read.routine_id(), "routine");
    assert_eq!(child_read.routine_run_id(), "run-b");
    assert!(root.path().exists());
}

#[tokio::test]
async fn discovery_marker_refuses_wrong_current_owner_or_claim_without_creating_evidence() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let mut wrong = f.admission(false, true);
    wrong.runtime.instance_id = Uuid::new_v4();
    assert!(f.prepare(&intent, "run", &wrong).await.is_err());
    wrong.runtime.instance_id = f.host.identity().instance_id;
    wrong.execution_scope_id = None;
    assert!(f.prepare(&intent, "run", &wrong).await.is_err());
    let mut wrong = f.admission(false, true);
    wrong.project_id = "not-registered".into();
    assert!(f.prepare(&intent, "run", &wrong).await.is_err());

    let other = f.project.join("other");
    fs::create_dir(&other).unwrap();
    let other_lease = f.owner.claim_project(&other).unwrap();
    assert!(
        resolve_registered_routine_source(
            &f.host,
            &f.owner,
            &other_lease,
            &f.project_id,
            f.host.identity().machine.id,
            &f.admission(false, true).owner,
        )
        .is_err()
    );
    assert!(!f.path(&intent).exists());
    assert!(f.inventory().unwrap().is_empty());

    // The removed cached source must not be recreated by preparation.
    f.runtime
        .routines()
        .close_key(&IndexKey::Root(f.project.clone()))
        .await;
    assert!(
        f.prepare(&intent, "run", &f.admission(false, true))
            .await
            .is_err()
    );
    assert!(!f.path(&intent).exists());
}

#[tokio::test]
async fn discovery_marker_refuses_torn_corrupt_foreign_replaced_or_unknown_records() {
    let f = Fixture::new().await;
    let valid = RoutineDiscoveryIntent::generate();
    let admitted = f.admission(false, true);
    let marker = f.prepare(&valid, "run", &admitted).await.unwrap();
    let path = f.path(&valid);
    let raw = fs::read(&path).unwrap();

    // Interrupted exclusive creation is a blocker, not cleanup.
    let torn = RoutineDiscoveryIntent::generate();
    File::create(f.path(&torn)).unwrap();
    fs::set_permissions(f.path(&torn), Permissions::from_mode(0o600)).unwrap();
    assert!(f.inventory().is_err());
    assert!(f.prepare(&torn, "other-run", &admitted).await.is_err());
    assert!(f.path(&torn).exists());
    fs::remove_file(f.path(&torn)).unwrap();

    // Prefix is reserved across all versions.
    let unknown = f
        .config
        .join(".rt")
        .join(format!("{RESERVED_PREFIX}v2-{}", Uuid::new_v4()));
    fs::write(&unknown, &raw).unwrap();
    assert!(f.inventory().is_err());
    fs::remove_file(unknown).unwrap();
    let aliased = f.config.join(".rt").join(format!(
        "{}v1-{}",
        RESERVED_PREFIX.to_uppercase(),
        Uuid::new_v4()
    ));
    fs::write(&aliased, &raw).unwrap();
    assert!(f.inventory().is_err());
    fs::remove_file(aliased).unwrap();

    // Same file, corrupted contents, and valid-looking foreign binding.
    fs::write(&path, b"partial").unwrap();
    assert!(f.inventory().is_err());
    let mut changed: MarkerRecord = serde_json::from_slice(&raw).unwrap();
    changed.binding.runtime.machine_id = Uuid::new_v4();
    fs::write(&path, encode(&changed).unwrap()).unwrap();
    assert!(f.inventory().is_err());
    fs::write(&path, &raw).unwrap();

    // Linked and shared-permission marker files cannot supply evidence.
    let linked = f.config.join("extra-link");
    fs::hard_link(&path, &linked).unwrap();
    assert!(f.inventory().is_err());
    fs::remove_file(&linked).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
    assert!(f.inventory().is_err());
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();

    let original = f.config.join("original-marker");
    fs::rename(&path, &original).unwrap();
    symlink(&original, &path).unwrap();
    assert!(f.inventory().is_err());
    fs::remove_file(&path).unwrap();
    fs::copy(&original, &path).unwrap();
    assert!(f.inventory().is_err());
    assert!(f.prepare(&valid, "run", &admitted).await.is_err());
    fs::remove_file(&path).unwrap();
    fs::rename(original, &path).unwrap();
    assert!(marker.0 == f.inventory().unwrap().remove(0).0);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn discovery_marker_refuses_extended_acl_on_private_file_or_namespace() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let admitted = f.admission(false, true);
    f.prepare(&intent, "run", &admitted).await.unwrap();
    let path = f.path(&intent);
    let namespace = f.config.join(".rt");
    for (entry, mode) in [(&path, 0o600), (&namespace, 0o700)] {
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow read"])
            .arg(entry)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(fs::metadata(entry).unwrap().mode() & 0o7777, mode);
        assert!(f.inventory().is_err());
        assert!(f.prepare(&intent, "run", &admitted).await.is_err());
        let status = std::process::Command::new("/bin/chmod")
            .arg("-N")
            .arg(entry)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(f.inventory().unwrap().len(), 1);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn discovery_marker_refuses_extended_acl_on_private_file_or_namespace() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let admitted = f.admission(false, true);
    f.prepare(&intent, "run", &admitted).await.unwrap();
    let path = f.path(&intent);
    let namespace = f.config.join(".rt");
    for (entry, mode, owner_perms) in [(&path, 0o600, 6u16), (&namespace, 0o700, 7u16)] {
        // Native POSIX ACL xattr with a zero mask retains exact private
        // mode but adds ambiguous named-account evidence.
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (1u16, owner_perms, u32::MAX),
            (2, 4, 65534),
            (4, 0, u32::MAX),
            (16, 0, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        let file = File::open(entry).unwrap();
        // SAFETY: live descriptor, fixed NUL-terminated name, bounded valid ACL.
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    c"system.posix_acl_access".as_ptr(),
                    acl.as_ptr().cast(),
                    acl.len(),
                    0,
                )
            },
            0,
            "{}",
            io::Error::last_os_error()
        );
        assert_eq!(fs::metadata(entry).unwrap().mode() & 0o7777, mode);
        assert!(f.inventory().is_err());
        assert!(f.prepare(&intent, "run", &admitted).await.is_err());
        // SAFETY: same live descriptor and fixed ACL xattr.
        assert_eq!(
            unsafe { libc::fremovexattr(file.as_raw_fd(), c"system.posix_acl_access".as_ptr()) },
            0,
            "{}",
            io::Error::last_os_error()
        );
        assert_eq!(f.inventory().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn discovery_marker_refuses_replaced_held_namespace_and_does_not_initialize_it() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    f.prepare(&intent, "run", &f.admission(false, true))
        .await
        .unwrap();
    let original = f.config.join("original-namespace");
    let namespace = f.config.join(".rt");
    fs::rename(&namespace, &original).unwrap();
    fs::create_dir(&namespace).unwrap();
    fs::set_permissions(&namespace, Permissions::from_mode(0o700)).unwrap();
    assert!(f.inventory().is_err());
    assert!(
        f.prepare(&intent, "run", &f.admission(false, true))
            .await
            .is_err()
    );
    assert!(fs::read_dir(&namespace).unwrap().next().is_none());
    fs::remove_dir(&namespace).unwrap();
    fs::rename(original, namespace).unwrap();
    assert_eq!(f.inventory().unwrap().len(), 1);
}
