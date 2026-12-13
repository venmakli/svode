use super::*;
use crate::project_runtime::ProjectHost;
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use svode_core::{
    index::IndexKey,
    process::execution_scope::{ExecutionScopeKind, ExecutionScopeObservation},
    project::registry,
    routines::{
        automatic_admission::{
            AutomaticAdmission, AutomaticAdmitResult, AutomaticCoordination, admit_local_automatic,
            fail_admitted_property_action, permit_admitted_property_action,
            read_admitted_property_action, settle_permitted_property_action,
        },
        boot_witness::{LocalBootObservation, RoutineBootScope, RoutineBootWitness},
        model::{
            CollectionEvent, RoutineAction, RoutineActionTarget, RoutineDefinition,
            RoutineExecutionTrigger, RoutineRunAdmission, RoutineRunInitiator,
            RoutineRunReasonCode, RoutineRunTerminalStatus, RoutineTrigger,
        },
        observation::{CollectionEventPayload, IndexedItemSnapshot},
        operational::{
            RoutineRunAdmitResult, RoutineRunChange, RoutineRunChangeResult, admit_run,
            change_admitted_run, read_run_by_id, release_admitted_scope_after_boot,
        },
        parser::execution_fingerprint,
        storage::database_path,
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
        fs::set_permissions(root.path(), Permissions::from_mode(0o700)).unwrap();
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
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        owner
            .initialize_fresh_routine_discovery_for_test(&host)
            .unwrap();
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
            manual_request: None,
            boot_witness: None,
            execution_scope_id: scoped.then(Uuid::new_v4),
            property_owner_boot_witness: None,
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

    async fn clear(&self, marker: &RoutineDiscoveryMarker) -> Result<(), RoutineDiscoveryError> {
        self.owner
            .clear_settled_routine_discovery(&self.host, &self.lease, &self.runtime, marker)
            .await
    }

    async fn root_pool(&self) -> SqlitePool {
        self.runtime
            .routines()
            .reopen_current_verified(&IndexKey::Root(self.project.clone()), &self.project)
            .await
            .unwrap()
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
    let anchor = integrity_anchor(&f.config);
    for (entry, mode) in [
        (&path, 0o600),
        (&namespace, 0o700),
        (&anchor, 0o600),
        (&f.config, 0o700),
    ] {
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
    use std::os::fd::AsRawFd;

    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let admitted = f.admission(false, true);
    f.prepare(&intent, "run", &admitted).await.unwrap();
    let path = f.path(&intent);
    let namespace = f.config.join(".rt");
    let anchor = integrity_anchor(&f.config);
    for (entry, mode, owner_perms) in [
        (&path, 0o600, 6u16),
        (&namespace, 0o700, 7u16),
        (&anchor, 0o600, 6u16),
        (&f.config, 0o700, 7u16),
    ] {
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

fn fixture_time() -> DateTime<Utc> {
    "2026-12-07T12:34:56Z".parse().unwrap()
}

fn fixture_boot(machine: Uuid) -> LocalBootObservation {
    #[cfg(target_os = "macos")]
    return LocalBootObservation::from_macos_read(machine, Uuid::new_v4()).unwrap();
    #[cfg(target_os = "linux")]
    return LocalBootObservation::from_linux_read(machine, Uuid::new_v4()).unwrap();
}

/// Historical bound-scope and protocol-terminal row, using already valid
/// durable storage. Synthetic boot observations are confined to this fixture;
/// no agent/provider is launched, and no host is rebooted.
async fn admit_marker_acp(
    f: &Fixture,
    intent: &RoutineDiscoveryIntent,
    id: &str,
    bound: bool,
) -> (
    RoutineDiscoveryMarker,
    RoutineBootScope,
    LocalBootObservation,
) {
    admit_marker_acp_with_state(
        f,
        intent,
        id,
        false,
        bound,
        bound,
        fixture_boot(f.host.identity().machine.id),
    )
    .await
}

async fn admit_marker_acp_with_state(
    f: &Fixture,
    intent: &RoutineDiscoveryIntent,
    id: &str,
    child: bool,
    bound: bool,
    terminal: bool,
    prior: LocalBootObservation,
) -> (
    RoutineDiscoveryMarker,
    RoutineBootScope,
    LocalBootObservation,
) {
    let mut admission = f.admission(child, true);
    let scope = RoutineBootScope {
        project_id: admission.project_id.clone(),
        owner: admission.owner.clone(),
        runtime: admission.runtime,
        routine_id: "routine".into(),
        routine_run_id: id.into(),
        launch_id: format!("fixture-launch-{id}"),
    };
    let (_, physical) = resolve_registered_routine_source(
        &f.host,
        &f.owner,
        &f.lease,
        &scope.project_id,
        scope.runtime.machine_id,
        &scope.owner,
    )
    .unwrap();
    admission.boot_witness = RoutineBootWitness::new_bound(scope.clone(), prior, physical);
    let definition = RoutineDefinition {
        name: Some("Routine".into()),
        description: None,
        enabled: Some(true),
        trigger: RoutineTrigger::Manual,
        action: RoutineAction::RunAgent {
            executor: "actor".into(),
        },
        body: "Fixture".into(),
    };
    let new_run = || NewAdmittedRoutineRun {
        routine_run_id: id,
        routine_id: "routine",
        definition_fingerprint: "fixture",
        definition: &definition,
        admission: &admission,
        operation_key: None,
        launch_id: Some(&scope.launch_id),
        accepted_at: fixture_time(),
    };
    let marker = f
        .owner
        .prepare_routine_discovery(&f.host, &f.lease, &f.runtime, intent, &new_run())
        .await
        .unwrap();
    let (key, dir) = if child {
        (
            IndexKey::Space {
                project: f.project.clone(),
                space_id: "child".into(),
            },
            f.project.join("child"),
        )
    } else {
        (IndexKey::Root(f.project.clone()), f.project.clone())
    };
    let pool = f
        .runtime
        .routines()
        .reopen_current_verified(&key, &dir)
        .await
        .unwrap();
    assert!(matches!(
        admit_run(&pool, new_run()).await.unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    if bound {
        let scope_id = admission.execution_scope_id.unwrap();
        let observation = fixture_execution_scope(scope_id);
        sqlx::query("UPDATE routine_runs SET execution_scope_json = ? WHERE routine_run_id = ?")
            .bind(serde_json::to_string(&observation).unwrap())
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        if terminal {
            sqlx::query("UPDATE routine_runs SET terminal_status = 'done', terminal_reason = 'original protocol result', terminal_observed_at = ?, updated_at = ?, session_status = NULL WHERE routine_run_id = ?")
            .bind("2026-12-07T12:34:57Z").bind("2026-12-07T12:34:57Z").bind(id).execute(&pool).await.unwrap();
        }
    }
    (marker, scope, prior)
}

fn fixture_execution_scope(scope_id: Uuid) -> ExecutionScopeObservation {
    #[cfg(target_os = "linux")]
    let kind: ExecutionScopeKind = {
        let unit = format!("svode-execution-{}.scope", scope_id.simple());
        serde_json::from_value(serde_json::json!({
            "kind": "linux_systemd",
            "unit": unit,
            "invocation": Uuid::new_v4().simple().to_string(),
            "controlGroup": format!("/user.scope/{unit}"),
        }))
        .unwrap()
    };
    #[cfg(target_os = "macos")]
    let kind = ExecutionScopeKind::UnixBootOnly;
    let observation = ExecutionScopeObservation { id: scope_id, kind };
    assert!(observation.valid());
    observation
}

async fn release_marker_acp(
    f: &Fixture,
    marker: &RoutineDiscoveryMarker,
    scope: &RoutineBootScope,
) {
    let pool = f.root_pool().await;
    assert_eq!(
        release_admitted_scope_after_boot(
            &pool,
            scope,
            marker.physical_binding(),
            Some(fixture_boot(scope.runtime.machine_id)),
            fixture_time() + chrono::Duration::seconds(2),
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
}

async fn admit_marker_property(
    f: &Fixture,
    intent: &RoutineDiscoveryIntent,
    id: &str,
) -> RoutineDiscoveryMarker {
    admit_marker_property_with_boot(f, intent, id, None).await
}

async fn admit_marker_property_with_boot(
    f: &Fixture,
    intent: &RoutineDiscoveryIntent,
    id: &str,
    prior: Option<LocalBootObservation>,
) -> RoutineDiscoveryMarker {
    let mut admission = f.admission(false, false);
    admission.owner.kind = RoutineOwnerKind::Collection;
    admission.owner.owner_path = "tasks".into();
    admission.trigger = RoutineExecutionTrigger::Event {
        event: CollectionEvent::ItemCreated,
        entry_path: "tasks/Item.md".into(),
    };
    if let Some(prior) = prior {
        let (_, physical) = resolve_registered_routine_source(
            &f.host,
            &f.owner,
            &f.lease,
            &admission.project_id,
            admission.runtime.machine_id,
            &admission.owner,
        )
        .unwrap();
        admission.property_owner_boot_witness = Some(Box::new(
            PropertyOwnerBootWitness::new(
                &admission,
                "routine",
                id,
                intent.id(),
                f.host.identity().owner(),
                physical,
                prior,
            )
            .unwrap(),
        ));
    }
    let definition = RoutineDefinition {
        name: Some("Property".into()),
        description: None,
        enabled: Some(true),
        trigger: RoutineTrigger::Event {
            event: CollectionEvent::ItemCreated,
            match_: None,
        },
        action: RoutineAction::UpdateProperties {
            target: RoutineActionTarget::TriggerItem,
            set: std::collections::BTreeMap::from([("status".into(), serde_json::json!("Done"))]),
        },
        body: String::new(),
    };
    let fingerprint = execution_fingerprint(&definition);
    let new_run = || NewAdmittedRoutineRun {
        routine_run_id: id,
        routine_id: "routine",
        definition_fingerprint: &fingerprint,
        definition: &definition,
        admission: &admission,
        operation_key: None,
        launch_id: None,
        accepted_at: fixture_time(),
    };
    let marker = f
        .owner
        .prepare_routine_discovery(&f.host, &f.lease, &f.runtime, intent, &new_run())
        .await
        .unwrap();
    let pool = f.root_pool().await;
    let item = IndexedItemSnapshot {
        repository_path: f.project.to_string_lossy().into_owned(),
        collection_path: "tasks".into(),
        item_path: "tasks/Item.md".into(),
        title: "Item".into(),
        fields: std::collections::BTreeMap::new(),
        created: fixture_time().to_rfc3339(),
        updated: fixture_time().to_rfc3339(),
    };
    let payload = CollectionEventPayload {
        repository_path: item.repository_path.clone(),
        collection_path: item.collection_path.clone(),
        item_path: item.item_path.clone(),
        event_type: CollectionEvent::ItemCreated.as_str().into(),
        property_key: None,
        old_value: None,
        new_value: None,
        old_item: None,
        new_item: Some(item),
        observed_at: fixture_time().to_rfc3339(),
        source_kind: "managed".into(),
        origin: Some("managed".into()),
        routine_run_id: None,
        lineage_depth: 0,
        execution_run_id: None,
    };
    sqlx::query("INSERT INTO routine_event_queue (queue_key,event_key,owner_path,routine_id,definition_fingerprint,event_type,entry_path,payload_json,observed_at,state) VALUES (?,?,'tasks','routine',?,?,'tasks/Item.md',?,?,'pending')")
        .bind(id).bind(id).bind(&fingerprint).bind(CollectionEvent::ItemCreated.as_str())
        .bind(serde_json::to_string(&payload).unwrap()).bind(fixture_time().to_rfc3339()).execute(&pool).await.unwrap();
    let request = AutomaticAdmission::new(
        "fixture-repo",
        AutomaticCoordination::Event {
            queue_key: id.into(),
            event_key: id.into(),
        },
        new_run(),
    )
    .unwrap();
    assert!(matches!(
        admit_local_automatic(
            &pool,
            &request,
            fixture_time() + chrono::Duration::minutes(1)
        )
        .await
        .unwrap(),
        AutomaticAdmitResult::Admitted(_)
    ));
    marker
}

#[tokio::test]
async fn discovery_clearance_requires_release_not_terminal_or_absent_scope() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let (marker, scope, prior) = admit_marker_acp(&f, &intent, "bound", true).await;
    let bytes = fs::read(f.path(&intent)).unwrap();
    // A normal terminal outcome with scope fence is not enough.
    assert!(f.clear(&marker).await.is_err());
    let pool = f.root_pool().await;
    assert_eq!(
        release_admitted_scope_after_boot(
            &pool,
            &scope,
            marker.physical_binding(),
            Some(prior),
            fixture_time() + chrono::Duration::seconds(2),
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert!(f.clear(&marker).await.is_err());
    assert_eq!(fs::read(f.path(&intent)).unwrap(), bytes);
    release_marker_acp(&f, &marker, &scope).await;
    let before = read_run_by_id(&pool, "bound").await.unwrap().unwrap();
    assert!(before.scope_cessation_at.is_some());
    // A corrupt release value must remain blocked even when the row
    // still reports its normal historical outcome.
    sqlx::query(
        "UPDATE routine_runs SET scope_cessation_at = 'invalid' WHERE routine_run_id = 'bound'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(f.clear(&marker).await.is_err());
    assert_eq!(fs::read(f.path(&intent)).unwrap(), bytes);
    sqlx::query("UPDATE routine_runs SET scope_cessation_at = ? WHERE routine_run_id = 'bound'")
        .bind(&before.scope_cessation_at)
        .execute(&pool)
        .await
        .unwrap();
    f.clear(&marker).await.unwrap();
    assert!(!f.path(&intent).exists());
    assert!(f.inventory().unwrap().is_empty());
    assert_eq!(
        read_run_by_id(&pool, "bound").await.unwrap().unwrap(),
        before
    );
    // A retry with lost marker evidence cannot invent clearance.
    assert!(f.clear(&marker).await.is_err());

    let intent = RoutineDiscoveryIntent::generate();
    let (marker, scope, _) = admit_marker_acp(&f, &intent, "unbound", false).await;
    assert_eq!(
        change_admitted_run(
            &pool,
            "unbound",
            scope.runtime,
            fixture_time() + chrono::Duration::seconds(1),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Failed,
                reason: Some(RoutineRunReasonCode::DispatchFailed),
                detail: None,
                refusal: None,
            },
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert!(f.clear(&marker).await.is_err());
    assert!(f.path(&intent).exists());

    let absent = RoutineDiscoveryIntent::generate();
    let marker = f
        .prepare(&absent, "missing", &f.admission(false, true))
        .await
        .unwrap();
    assert!(f.clear(&marker).await.is_err());
    assert!(f.path(&absent).exists());
}

#[tokio::test]
async fn discovery_clearance_exact_definitive_property_outcome_and_queue() {
    let f = Fixture::new().await;
    for (id, outcome) in [
        ("done", Some(Ok(()))),
        ("error", Some(Err("fixture action failure"))),
        ("before", None),
    ] {
        let intent = RoutineDiscoveryIntent::generate();
        let marker = admit_marker_property(&f, &intent, id).await;
        assert!(f.clear(&marker).await.is_err());
        let pool = f.root_pool().await;
        let action = read_admitted_property_action(&pool, id, marker.runtime())
            .await
            .unwrap()
            .unwrap();
        let result = match outcome {
            Some(outcome) => {
                let permit = permit_admitted_property_action(&pool, action, marker.runtime())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(f.clear(&marker).await.is_err());
                settle_permitted_property_action(
                    &pool,
                    permit,
                    marker.runtime(),
                    fixture_time() + chrono::Duration::seconds(1),
                    outcome,
                )
                .await
                .unwrap()
            }
            None => fail_admitted_property_action(
                &pool,
                action,
                marker.runtime(),
                fixture_time() + chrono::Duration::seconds(1),
                "fixture refusal",
            )
            .await
            .unwrap(),
        };
        assert_eq!(result, RoutineRunChangeResult::Applied);
        let original = read_run_by_id(&pool, id).await.unwrap().unwrap();
        // A terminal-looking row without its matching durable event is not
        // definitive positive proof, even when the SQL blocker is gone.
        let previous_state: String =
            sqlx::query_scalar("SELECT state FROM routine_event_queue WHERE queue_key = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query("UPDATE routine_event_queue SET state = 'active' WHERE queue_key = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(f.clear(&marker).await.is_err());
        assert!(f.path(&intent).exists());
        sqlx::query("UPDATE routine_event_queue SET state = ? WHERE queue_key = ?")
            .bind(previous_state)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        f.clear(&marker).await.unwrap();
        assert!(!f.path(&intent).exists());
        assert_eq!(read_run_by_id(&pool, id).await.unwrap().unwrap(), original);
    }
}

#[tokio::test]
async fn discovery_clearance_refuses_other_row_wrong_claim_store_and_registration() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let (marker, scope, _) = admit_marker_acp(&f, &intent, "bound", true).await;
    release_marker_acp(&f, &marker, &scope).await;
    let path = f.path(&intent);
    let bytes = fs::read(&path).unwrap();

    // A valid but different old owner/scope is not this observed marker.
    let mut different = f.admission(false, true);
    different.boot_witness = None;
    let other = RoutineDiscoveryIntent::generate();
    let wrong = f.prepare(&other, "bound", &different).await.unwrap();
    assert!(f.clear(&wrong).await.is_err());
    assert!(f.path(&other).exists());

    let other_project = f.root.path().join("other");
    fs::create_dir(&other_project).unwrap();
    let other_lease = f.owner.claim_project(&other_project).unwrap();
    assert!(
        f.owner
            .clear_settled_routine_discovery(&f.host, &other_lease, &f.runtime, &marker)
            .await
            .is_err()
    );
    // Exact row exists but path now describes another DB incarnation.
    let db = database_path(&f.project);
    let saved = f.root.path().join("original-db");
    fs::rename(&db, &saved).unwrap();
    fs::copy(&saved, &db).unwrap();
    assert!(f.clear(&marker).await.is_err());
    fs::remove_file(&db).unwrap();
    fs::rename(&saved, &db).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);

    // Change the actual registered physical root before clearance.
    let mut registry = registry::read(&f.config).unwrap();
    let entry = registry
        .spaces
        .iter_mut()
        .find(|entry| entry.id == f.project_id)
        .unwrap();
    let original = entry.path.clone();
    entry.path = other_project.to_string_lossy().into_owned();
    registry::write(&f.config, &registry).unwrap();
    assert!(f.clear(&marker).await.is_err());
    registry
        .spaces
        .iter_mut()
        .find(|entry| entry.id == f.project_id)
        .unwrap()
        .path = original;
    registry::write(&f.config, &registry).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    f.clear(&marker).await.unwrap();
    assert!(f.path(&other).exists());
}

#[tokio::test]
async fn discovery_clearance_refuses_torn_replaced_or_interrupted_namespace_observation() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let (marker, scope, _) = admit_marker_acp(&f, &intent, "bound", true).await;
    release_marker_acp(&f, &marker, &scope).await;
    let path = f.path(&intent);
    let bytes = fs::read(&path).unwrap();

    // Another ownership transaction (e.g. a concurrent operation) can
    // never be bypassed or trigger deletion while it is held.
    let hold = f.owner.discovery_transaction(&f.host).unwrap();
    assert!(f.clear(&marker).await.is_err());
    drop(hold);
    assert_eq!(fs::read(&path).unwrap(), bytes);

    fs::write(&path, b"partial").unwrap();
    assert!(f.clear(&marker).await.is_err());
    assert_eq!(fs::read(&path).unwrap(), b"partial");
    fs::write(&path, &bytes).unwrap();

    let original = f.root.path().join("original-marker");
    fs::rename(&path, &original).unwrap();
    fs::copy(&original, &path).unwrap();
    assert!(f.clear(&marker).await.is_err());
    assert!(path.exists() && original.exists());
    fs::remove_file(&path).unwrap();
    fs::rename(original, &path).unwrap();

    // Simulate interruption after an observation: no unlink occurs.
    let transaction = f.owner.discovery_transaction(&f.host).unwrap();
    let namespace = f
        .owner
        .checked_discovery_namespace(&f.host, &transaction)
        .unwrap();
    let inventory = namespace.verify_continuity().unwrap();
    let name = marker_name(intent.id());
    let (observed, descriptor) = namespace.read(&name, false).unwrap();
    let before = descriptor.metadata().unwrap();
    fs::write(&path, b"interruption").unwrap();
    assert!(
        namespace
            .unlink_observed(&inventory.anchor, &name, &observed, &descriptor, &before)
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), b"interruption");
    drop((namespace, transaction));
    fs::write(&path, &bytes).unwrap();
    f.clear(&marker).await.unwrap();
    assert!(f.inventory().unwrap().is_empty());
}

#[tokio::test]
async fn discovery_clearance_new_owner_can_clear_exact_existing_release() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let (marker, scope, _) = admit_marker_acp(&f, &intent, "bound", true).await;
    release_marker_acp(&f, &marker, &scope).await;
    let pool = f.root_pool().await;
    let before = read_run_by_id(&pool, "bound").await.unwrap().unwrap();
    drop(pool);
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
    drop((runtime, lease, owner, host));
    let next_host = RuntimeHost::open(&config).unwrap();
    assert_ne!(next_host.identity().instance_id, scope.runtime.instance_id);
    let next_owner = LocalOwner::elect_for_test(&next_host).unwrap();
    let next_claim = next_owner.claim_project(&project).unwrap();
    let next_runtime = ProjectRuntime::prepared_routines();
    next_runtime
        .open_claimed_project(&NoEffects, &project, next_claim.clone())
        .await
        .unwrap();
    next_runtime.await_index_tasks().await;
    let key = IndexKey::Root(project.clone());
    let next_pool = next_runtime
        .routines()
        .reopen_current_verified(&key, &project)
        .await
        .unwrap();
    let observed = next_owner
        .routine_discovery_inventory(&next_host)
        .unwrap()
        .remove(0);
    assert!(observed.0 == marker.0);
    next_owner
        .clear_settled_routine_discovery(&next_host, &next_claim, &next_runtime, &observed)
        .await
        .unwrap();
    assert!(
        next_owner
            .routine_discovery_inventory(&next_host)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        read_run_by_id(&next_pool, "bound").await.unwrap().unwrap(),
        before
    );
    assert!(root.path().exists());
}

fn integrity_anchor(config: &Path) -> PathBuf {
    config.join("routine-discovery-integrity-v1")
}

#[test]
fn discovery_continuity_native_fresh_initialization_is_explicit_and_not_a_missing_read() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config");
    let host = RuntimeHost::open(&config).unwrap();
    let owner = LocalOwner::elect_for_test(&host).unwrap();
    let anchor = integrity_anchor(&config);
    assert!(owner.routine_discovery_inventory(&host).is_err());
    let diagnostic = owner.routine_discovery_diagnostics(&host).unwrap();
    assert!(!diagnostic.continuity_verified);
    assert_eq!(diagnostic.observed_intent_ids, Some(vec![]));
    assert!(!anchor.exists());
    owner
        .initialize_fresh_routine_discovery_for_test(&host)
        .unwrap();
    let initial = fs::read(&anchor).unwrap();
    assert!(owner.routine_discovery_inventory(&host).unwrap().is_empty());
    assert!(
        owner
            .initialize_fresh_routine_discovery_for_test(&host)
            .is_err()
    );
    assert_eq!(fs::read(&anchor).unwrap(), initial);
    let metadata = fs::metadata(&anchor).unwrap();
    assert_eq!(metadata.mode() & 0o7777, 0o600);
    assert_eq!(metadata.nlink(), 1);
    drop((owner, host));
    let host = RuntimeHost::open(&config).unwrap();
    let owner = LocalOwner::elect_for_test(&host).unwrap();
    assert!(owner.routine_discovery_inventory(&host).unwrap().is_empty());
    fs::remove_file(&anchor).unwrap();
    assert!(owner.routine_discovery_inventory(&host).is_err());
    assert!(
        owner
            .initialize_fresh_routine_discovery_for_test(&host)
            .is_err()
    );
    assert!(!anchor.exists());
}

#[tokio::test]
async fn discovery_continuity_native_create_repeat_clear_and_reopen_exact_anchor() {
    let f = Fixture::new().await;
    let anchor = integrity_anchor(&f.config);
    let empty = fs::read(&anchor).unwrap();
    let initial = MarkerFile::inspect(&fs::metadata(&anchor).unwrap(), &f.owner.uid()).unwrap();
    let intent = RoutineDiscoveryIntent::generate();
    let (marker, scope, _) = admit_marker_acp(&f, &intent, "bound", true).await;
    let populated = fs::read(&anchor).unwrap();
    assert_ne!(empty, populated);
    assert_eq!(f.inventory().unwrap().len(), 1);
    let second = RoutineDiscoveryIntent::generate();
    let second_admission = f.admission(false, true);
    let m = f
        .prepare(&second, "other", &second_admission)
        .await
        .unwrap();
    let both = fs::read(&anchor).unwrap();
    assert_ne!(both, populated);
    // An exact idempotent marker retry cannot rewrite or replace the anchor.
    let same = f
        .prepare(&second, "other", &second_admission)
        .await
        .unwrap();
    assert!(same.0 == m.0);
    assert!(
        f.prepare(&second, "different", &second_admission)
            .await
            .is_err()
    );
    assert_eq!(fs::read(&anchor).unwrap(), both);
    assert!(
        MarkerFile::inspect(&fs::metadata(&anchor).unwrap(), &f.owner.uid()).unwrap() == initial
    );
    release_marker_acp(&f, &marker, &scope).await;
    f.clear(&marker).await.unwrap();
    assert!(!f.path(&intent).exists());
    assert_eq!(f.inventory().unwrap().len(), 1);
    assert_ne!(fs::read(&anchor).unwrap(), both);
    assert!(
        MarkerFile::inspect(&fs::metadata(&anchor).unwrap(), &f.owner.uid()).unwrap() == initial
    );
    f.runtime.close_project(&NoEffects, &f.project, false).await;
    let Fixture {
        root,
        config,
        owner,
        host,
        lease,
        runtime,
        ..
    } = f;
    drop((runtime, lease, owner, host));
    let host = RuntimeHost::open(&config).unwrap();
    let owner = LocalOwner::elect_for_test(&host).unwrap();
    let observed = owner.routine_discovery_inventory(&host).unwrap();
    assert_eq!(observed.len(), 1);
    assert!(observed[0].0 == m.0);
    assert!(root.path().exists());
}

#[tokio::test]
async fn discovery_continuity_native_one_lost_or_replaced_marker_blocks_other_exact_clearance() {
    let f = Fixture::new().await;
    let first = RoutineDiscoveryIntent::generate();
    let (marker, scope, _) = admit_marker_acp(&f, &first, "bound", true).await;
    release_marker_acp(&f, &marker, &scope).await;
    let second = RoutineDiscoveryIntent::generate();
    let admission = f.admission(true, false);
    f.prepare(&second, "other", &admission).await.unwrap();
    let anchor = integrity_anchor(&f.config);
    let original_anchor = fs::read(&anchor).unwrap();
    let lost = f.path(&second);
    let original = f.config.join("held-original-marker");
    fs::rename(&lost, &original).unwrap();
    assert!(f.inventory().is_err());
    assert!(f.clear(&marker).await.is_err());
    assert!(f.prepare(&second, "other", &admission).await.is_err());
    assert!(!lost.exists());
    assert!(f.path(&first).exists());
    let diagnostic = f.owner.routine_discovery_diagnostics(&f.host).unwrap();
    assert!(!diagnostic.continuity_verified);
    assert_eq!(diagnostic.observed_intent_ids, Some(vec![first.id()]));
    fs::copy(&original, &lost).unwrap();
    assert!(f.inventory().is_err());
    assert!(f.clear(&marker).await.is_err());
    assert_eq!(fs::read(&anchor).unwrap(), original_anchor);
}

#[tokio::test]
async fn discovery_continuity_native_valid_looking_same_file_change_and_anchor_rollback_refuse() {
    let f = Fixture::new().await;
    let anchor = integrity_anchor(&f.config);
    let empty = fs::read(&anchor).unwrap();
    let intent = RoutineDiscoveryIntent::generate();
    let admission = f.admission(false, true);
    f.prepare(&intent, "run", &admission).await.unwrap();
    let path = f.path(&intent);
    let marker_bytes = fs::read(&path).unwrap();
    let anchor_bytes = fs::read(&anchor).unwrap();
    let mut changed: MarkerRecord = serde_json::from_slice(&marker_bytes).unwrap();
    changed.binding.routine_run_id = "changed-but-well-formed".into();
    fs::write(&path, encode(&changed).unwrap()).unwrap();
    // The old marker self-binding alone would consider this another valid
    // original file. The complete integrity anchor must detect byte drift.
    let transaction = f.owner.discovery_transaction(&f.host).unwrap();
    let namespace = f
        .owner
        .checked_discovery_namespace(&f.host, &transaction)
        .unwrap();
    assert!(namespace.read(&marker_name(intent.id()), false).is_ok());
    drop((namespace, transaction));
    assert!(f.inventory().is_err());
    assert_eq!(fs::read(&anchor).unwrap(), anchor_bytes);
    fs::write(&path, marker_bytes).unwrap();
    // A retained old valid-looking empty anchor in the same inode cannot
    // authorize absence/adopt a new set of present markers.
    fs::write(&anchor, &empty).unwrap();
    assert!(f.inventory().is_err());
    assert!(f.prepare(&intent, "run", &admission).await.is_err());
    assert!(f.path(&intent).exists());
    assert_eq!(fs::read(&anchor).unwrap(), empty);
}

#[tokio::test]
async fn discovery_continuity_native_missing_copied_linked_and_foreign_anchor_refuse() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let admission = f.admission(false, true);
    f.prepare(&intent, "run", &admission).await.unwrap();
    let anchor = integrity_anchor(&f.config);
    let bytes = fs::read(&anchor).unwrap();
    let extra = f.config.join("anchor-link");
    fs::hard_link(&anchor, &extra).unwrap();
    assert!(f.inventory().is_err());
    fs::remove_file(&extra).unwrap();
    fs::set_permissions(&anchor, Permissions::from_mode(0o644)).unwrap();
    assert!(f.inventory().is_err());
    fs::set_permissions(&anchor, Permissions::from_mode(0o600)).unwrap();
    fs::write(&anchor, b"partial").unwrap();
    assert!(f.inventory().is_err());
    fs::write(&anchor, &bytes).unwrap();
    let mut changed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    changed["binding"]["machine"] = serde_json::json!(Uuid::new_v4());
    fs::write(&anchor, serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(f.inventory().is_err());
    fs::write(&anchor, &bytes).unwrap();
    let original = f.config.join("original-anchor");
    fs::rename(&anchor, &original).unwrap();
    assert!(f.inventory().is_err());
    assert!(f.prepare(&intent, "run", &admission).await.is_err());
    assert!(!anchor.exists());
    symlink(&original, &anchor).unwrap();
    assert!(f.inventory().is_err());
    fs::remove_file(&anchor).unwrap();
    fs::copy(&original, &anchor).unwrap();
    assert!(f.inventory().is_err());
    assert_eq!(fs::read(&anchor).unwrap(), bytes);
    assert!(f.path(&intent).exists());
}

#[tokio::test]
async fn discovery_continuity_native_recreated_namespace_after_restart_is_not_empty_proof() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    f.prepare(&intent, "run", &f.admission(true, false))
        .await
        .unwrap();
    f.runtime.close_project(&NoEffects, &f.project, false).await;
    let Fixture {
        root,
        config,
        host,
        owner,
        lease,
        runtime,
        ..
    } = f;
    drop((runtime, lease, owner, host));
    let old = config.join("former-owner-namespace");
    fs::rename(config.join(".rt"), &old).unwrap();
    let host = RuntimeHost::open(&config).unwrap();
    let owner = LocalOwner::elect_for_test(&host).unwrap();
    let before = fs::read(integrity_anchor(&config)).unwrap();
    assert!(owner.routine_discovery_inventory(&host).is_err());
    let diagnostic = owner.routine_discovery_diagnostics(&host).unwrap();
    assert!(!diagnostic.continuity_verified);
    assert_eq!(diagnostic.observed_intent_ids, Some(vec![]));
    assert!(
        owner
            .initialize_fresh_routine_discovery_for_test(&host)
            .is_err()
    );
    assert_eq!(fs::read(integrity_anchor(&config)).unwrap(), before);
    assert!(
        old.join(marker_name(intent.id()).to_str().unwrap())
            .exists()
    );
    assert!(root.path().exists());
}

#[tokio::test]
async fn discovery_continuity_native_copied_installation_state_after_restart_refuses() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    f.prepare(&intent, "run", &f.admission(true, false))
        .await
        .unwrap();
    f.runtime.close_project(&NoEffects, &f.project, false).await;
    let Fixture {
        root,
        config,
        host,
        owner,
        lease,
        runtime,
        ..
    } = f;
    let old_machine = host.identity().machine.id;
    drop((runtime, lease, owner, host));
    let old = root.path().join("former-installation");
    fs::rename(&config, &old).unwrap();
    fs::create_dir(&config).unwrap();
    fs::set_permissions(&config, Permissions::from_mode(0o700)).unwrap();
    // Copy the installation identity *and* anchor bytes, without the
    // original physical installation/ownership directory or file identity.
    for entry in fs::read_dir(&old).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            fs::copy(entry.path(), config.join(entry.file_name())).unwrap();
        }
    }
    let host = RuntimeHost::open(&config).unwrap();
    assert_eq!(host.identity().machine.id, old_machine);
    let owner = LocalOwner::elect_for_test(&host).unwrap();
    assert!(owner.routine_discovery_inventory(&host).is_err());
    assert!(
        owner
            .initialize_fresh_routine_discovery_for_test(&host)
            .is_err()
    );
    assert!(
        old.join(".rt")
            .join(marker_name(intent.id()).to_str().unwrap())
            .exists()
    );
}

#[tokio::test]
async fn discovery_continuity_native_interrupted_create_and_clear_never_adopt_or_infer_absence() {
    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let admission = f.admission(false, true);
    let marker = f.prepare(&intent, "run", &admission).await.unwrap();
    let anchor = integrity_anchor(&f.config);
    let before = fs::read(&anchor).unwrap();
    let extra = RoutineDiscoveryIntent::generate();
    let transaction = f.owner.discovery_transaction(&f.host).unwrap();
    let namespace = f
        .owner
        .checked_discovery_namespace(&f.host, &transaction)
        .unwrap();
    let mut binding = marker.0.binding.clone();
    binding.intent_id = extra.id();
    binding.routine_run_id = "unpublished".into();
    // Simulate interruption after actual durable marker creation but
    // before publishing the exact new integrity set (not a recovery path).
    namespace.persist_marker(binding, false).unwrap();
    drop((namespace, transaction));
    assert!(f.inventory().is_err());
    assert!(f.prepare(&extra, "unpublished", &admission).await.is_err());
    assert!(f.path(&extra).exists());
    assert_eq!(fs::read(&anchor).unwrap(), before);

    let f = Fixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    let (marker, scope, _) = admit_marker_acp(&f, &intent, "bound", true).await;
    release_marker_acp(&f, &marker, &scope).await;
    let anchor = integrity_anchor(&f.config);
    let before = fs::read(&anchor).unwrap();
    let transaction = f.owner.discovery_transaction(&f.host).unwrap();
    let namespace = f
        .owner
        .checked_discovery_namespace(&f.host, &transaction)
        .unwrap();
    let name = marker_name(intent.id());
    let (record, file) = namespace.read(&name, false).unwrap();
    let snapshot = file.metadata().unwrap();
    // Simulate the other interrupted publication: exact observed marker
    // was durably removed, but the original anchor is still present.
    namespace
        .unlink_observed_marker(&name, &record, &file, &snapshot)
        .unwrap();
    drop((namespace, transaction, file));
    assert!(f.inventory().is_err());
    assert!(f.clear(&marker).await.is_err());
    let diagnostic = f.owner.routine_discovery_diagnostics(&f.host).unwrap();
    assert!(!diagnostic.continuity_verified);
    assert_eq!(diagnostic.observed_intent_ids, Some(vec![]));
    assert_eq!(fs::read(&anchor).unwrap(), before);
}

struct StartupFixture {
    _root: tempfile::TempDir,
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    project: PathBuf,
    address: crate::identity::ProjectAddress,
    runtime: ProjectRuntime,
    lifecycle: crate::lifecycle::Lifecycle,
}

impl StartupFixture {
    async fn restart(f: Fixture, project_id: String) -> Self {
        Self::restart_with(f, project_id, || {}).await
    }

    async fn restart_with(f: Fixture, project_id: String, after_close: impl FnOnce()) -> Self {
        Self::restart_with_old_identity(f, project_id, |_| after_close())
            .await
            .0
    }

    async fn restart_with_old_identity<T>(
        f: Fixture,
        project_id: String,
        after_close: impl FnOnce(&RuntimeHost) -> T,
    ) -> (Self, T) {
        use crate::lifecycle::*;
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
        runtime.close_all(&NoEffects).await;
        drop(runtime);
        drop(lease);
        drop(owner);
        let retained = after_close(&host);
        drop(host);
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let address = host.local_project_address(project_id);
        let (runtime, lifecycle) = ProjectRuntime::prepared_startup_recovery(
            host.clone(),
            owner.clone(),
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager,
                action: OwnerAction::ConfigureSupervisor,
            },
        )
        .unwrap();
        let unbound = owner.claim_project(&project).unwrap();
        assert!(
            runtime
                .routines()
                .hold_startup_discovery_store(&IndexKey::Root(project.clone()), &project)
                .await
                .is_err()
        );
        assert!(
            runtime
                .open_claimed_project(&NoEffects, &project, unbound.clone())
                .await
                .is_err()
        );
        runtime.claim_startup_project(&address).await.unwrap();
        assert!(runtime.owns_project_lease(&project, &unbound));
        assert!(runtime.index().project_roots().await.is_empty());
        assert!(
            runtime
                .routines()
                .open_keys_for_project(&project)
                .await
                .is_empty()
        );
        assert!(
            runtime
                .routines()
                .reopen_current_verified(&IndexKey::Root(project.clone()), &project)
                .await
                .is_err()
        );
        (
            Self {
                _root: root,
                host,
                owner,
                project,
                address,
                runtime,
                lifecycle,
            },
            retained,
        )
    }

    // Independent SQL assertions and injected writer contention only.
    // This is not the production recovery pool or ordinary reader route.
    async fn inspect_pool(&self) -> SqlitePool {
        sqlx::SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(database_path(&self.project))
                .create_if_missing(false),
        )
        .await
        .unwrap()
    }

    async fn open_clean(&self) {
        let claim = self.owner.claim_project(&self.project).unwrap();
        self.runtime
            .open_claimed_project(&NoEffects, &self.project, claim)
            .await
            .unwrap();
    }

    fn operation(&self, name: &str) -> crate::lifecycle::Work {
        crate::lifecycle::Work::Operation {
            operation: name.into(),
            address: crate::channel::RequestAddress::Project {
                project: self.address.clone(),
            },
        }
    }

    async fn assert_fenced(&self) {
        use crate::lifecycle::Work;
        let status = self.lifecycle.status();
        assert!(status.work.is_empty()); // historical protection is not fake Work
        for operation in ["routine", "git", "terminal"] {
            assert!(self.lifecycle.admit(self.operation(operation)).is_err());
        }
        assert!(
            self.lifecycle
                .admit_in_project(
                    Work::AgentTurn {
                        agent: "fixture".into(),
                        session: None,
                        cwd: self.project.clone(),
                    },
                    Some(self.address.clone())
                )
                .is_err()
        );
        assert!(
            self.lifecycle
                .admit_project_maintenance(self.address.clone(), "background_sync")
                .is_err()
        );
        assert!(
            self.lifecycle
                .admit_project_observation(
                    "read".into(),
                    crate::channel::RequestAddress::Project {
                        project: self.address.clone()
                    }
                )
                .is_ok()
        );
        assert!(self.lifecycle.has_pending_work());
        assert!(!self.lifecycle.stop_if_idle());
        assert!(!self.lifecycle.stop_for_update(Some(&status.confirmation)));
        let capability = self.lifecycle.bind_channel();
        let stop = (capability.dispatch)(
            crate::lifecycle::STOP_OPERATION,
            crate::registry::Invocation::Channel {
                context: None,
                address: crate::channel::ResolvedAddress::Host,
                params: serde_json::json!({"confirmation": status.confirmation})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        )
        .await;
        assert!(
            matches!(stop, Err(crate::RuntimeError::Operation { code, .. }) if code == "routine_startup_recovery_fenced")
        );

        assert!(
            self.lifecycle
                .begin_project_retirement(self.address.clone(), &self.project)
                .is_err()
        );
        assert!(self.runtime.hold_project(&self.project).is_none());
        assert!(self.runtime.hold_repository(&self.project).is_none());
        self.runtime
            .close_project(&NoEffects, &self.project, false)
            .await;
        self.runtime.close_all(&NoEffects).await;
        assert!(self.runtime.owns_project(&self.project));
        let other_host = RuntimeHost::open(self.host.config_dir()).unwrap();
        let embedded = LocalOwner::embedded(&other_host).unwrap();
        assert!(matches!(
            embedded.claim_project(&self.project),
            Err(LocalError::ProjectOwned(_))
        ));
    }
}

#[tokio::test]
async fn startup_recovery_clean_exact_claim_allows_prepared_admission() {
    let f = Fixture::new().await;
    // The existing non-startup protected composition retains the same
    // ordinary repository hold, without a startup preflight.
    assert!(f.runtime.hold_repository(&f.project).is_some());
    let id = f.project_id.clone();
    let startup = StartupFixture::restart(f, id).await;
    startup.assert_fenced().await;
    let unknown = startup.project.with_file_name("unregistered");
    fs::create_dir_all(unknown.join(".svode")).unwrap();
    fs::write(unknown.join(".svode/config.json"), r#"{"name":"Unknown"}"#).unwrap();
    let unrelated_claim = startup.owner.claim_project(&unknown).unwrap();
    assert!(
        startup
            .runtime
            .open_claimed_project(&NoEffects, &unknown, unrelated_claim)
            .await
            .is_err()
    );
    assert!(!startup.runtime.owns_project(&unknown));
    assert!(
        startup
            .runtime
            .observe_startup_project(&startup.address)
            .await
            .unwrap()
    );
    startup.open_clean().await;
    let operation = startup
        .lifecycle
        .admit(startup.operation("terminal"))
        .unwrap();
    assert_eq!(startup.lifecycle.status().work.len(), 1);
    assert!(startup.runtime.hold_project(&startup.project).is_some());
    assert!(startup.runtime.hold_repository(&startup.project).is_some());
    drop(operation);
    assert!(!startup.lifecycle.has_pending_work());
    startup
        .runtime
        .close_project(&NoEffects, &startup.project, false)
        .await;
    assert!(startup.runtime.owns_project(&startup.project));
    startup.open_clean().await;
    assert!(startup.lifecycle.stop_if_idle());
    startup.runtime.close_all(&NoEffects).await;
    assert!(!startup.runtime.owns_project(&startup.project));
}

#[tokio::test]
async fn startup_existing_store_scope_uses_exact_registered_root_and_space_without_index() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let project = f.project.clone();
    let child = project.join("child");
    let startup = StartupFixture::restart_with(f, id, || {
        // Remove only derived index files after the old owner's close.
        // Startup must recover from the preexisting routine DBs, not
        // accidentally recreate an index to obtain ordinary authority.
        for dir in [&project, &child] {
            let index = dir.join(".svode/index.db");
            if index.exists() {
                fs::remove_file(index).unwrap();
            }
        }
    })
    .await;
    let store = startup.runtime.routines();
    let root_key = IndexKey::Root(project.clone());
    let child_key = IndexKey::Space {
        project: project.clone(),
        space_id: "child".into(),
    };
    for (key, wrong) in [(&root_key, &child), (&child_key, &project)] {
        assert!(
            store
                .hold_startup_discovery_store(key, wrong)
                .await
                .is_err()
        );
    }
    let foreign = IndexKey::Root(child.clone());
    assert!(
        store
            .hold_startup_discovery_store(&foreign, &child)
            .await
            .is_err()
    );

    // Actual lease can exist but ordinary open/reads still have no
    // authority until the original complete startup cut is clean.
    let lease = startup.owner.claim_project(&project).unwrap();
    assert!(
        startup
            .runtime
            .open_claimed_project(&NoEffects, &project, lease.clone())
            .await
            .is_err()
    );
    assert!(store.get_or_create(&root_key, &project).await.is_err());
    assert!(
        store
            .hold_verified_discovery_store(&root_key, &project)
            .await
            .is_err()
    );
    let root_store = store
        .hold_startup_discovery_store(&root_key, &project)
        .await
        .unwrap();
    let child_store = store
        .hold_startup_discovery_store(&child_key, &child)
        .await
        .unwrap();
    let original_root = root_store.incarnation();
    let original_child = child_store.incarnation();
    assert!(!root_store.has_recovery_blockers().await.unwrap());
    assert!(!child_store.has_recovery_blockers().await.unwrap());
    drop((root_store, child_store));
    assert!(store.get_or_create(&root_key, &project).await.is_err());
    assert!(startup.lifecycle.status().work.is_empty());
    assert!(
        startup
            .runtime
            .observe_startup_project(&startup.address)
            .await
            .unwrap()
    );
    assert!(startup.runtime.index().project_roots().await.is_empty());
    assert!(!project.join(".svode/index.db").exists());
    assert!(!child.join(".svode/index.db").exists());

    startup.open_clean().await;
    assert!(startup.runtime.owns_project_lease(&project, &lease));
    assert!(
        store
            .observe_verified_incarnation(&root_key, &project)
            .await
            .unwrap()
            == original_root
    );
    assert!(
        store
            .observe_verified_incarnation(&child_key, &child)
            .await
            .unwrap()
            == original_child
    );
    assert!(
        store
            .hold_startup_discovery_store(&root_key, &project)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn startup_existing_store_scope_rechecks_held_and_waiting_sources() {
    for mode in ["registry", "space", "database"] {
        let f = Fixture::new().await;
        let id = f.project_id.clone();
        let startup = StartupFixture::restart(f, id).await;
        let child = startup.project.join("child");
        let key = IndexKey::Space {
            project: startup.project.clone(),
            space_id: "child".into(),
        };
        let store = startup.runtime.routines();
        let guard = store
            .hold_startup_discovery_store(&key, &child)
            .await
            .unwrap();
        let mut pending = Box::pin(store.hold_startup_discovery_store(&key, &child));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut pending)
                .await
                .is_err()
        );
        match mode {
            "registry" => {
                registry::mutate(startup.host.config_dir(), |registry| {
                    registry.spaces[0].path = child.to_str().unwrap().to_owned()
                })
                .unwrap();
            }
            "space" => fs::write(
                startup.project.join(".svode/config.json"),
                r#"{"name":"Project"}"#,
            )
            .unwrap(),
            _ => {
                let old = child.join(".svode/routines-original.db");
                fs::rename(database_path(&child), &old).unwrap();
                fs::copy(&old, database_path(&child)).unwrap();
            }
        }
        assert!(guard.recheck_incarnation().is_err(), "{mode}");
        drop(guard);
        assert!(pending.await.is_err(), "{mode}");
        assert!(
            store
                .hold_startup_discovery_store(&key, &child)
                .await
                .is_err(),
            "{mode}"
        );
        assert!(startup.lifecycle.has_pending_work());
        assert!(startup.runtime.index().project_roots().await.is_empty());
    }
}

#[tokio::test]
async fn startup_recovery_prior_normal_outcome_keeps_fence() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let intent = RoutineDiscoveryIntent::generate();
    let (marker, _, _) = admit_marker_acp(&f, &intent, "startup-terminal", true).await;
    let marker_path = f.path(&intent);
    let bytes = fs::read(&marker_path).unwrap();
    let startup = StartupFixture::restart(f, id).await;
    assert!(
        !startup
            .runtime
            .observe_startup_project(&startup.address)
            .await
            .unwrap()
    );
    startup.assert_fenced().await;
    assert_eq!(fs::read(marker_path).unwrap(), bytes);
    let pool = startup.inspect_pool().await;
    assert_eq!(
        svode_core::routines::operational::read_recovery_blockers(&pool)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        startup
            .owner
            .routine_discovery_inventory(&startup.host)
            .unwrap()[0]
            .intent_id(),
        marker.intent_id()
    );
}

#[tokio::test]
async fn startup_recovery_removed_retargeted_and_reregistered_physical_sources_stay_fenced() {
    for mode in ["removed-space", "retargeted-space", "new-registration"] {
        let f = Fixture::new().await;
        let intent = RoutineDiscoveryIntent::generate();
        let admission = f.admission(true, false);
        let marker = f.prepare(&intent, "old-child", &admission).await.unwrap();
        let marker_path = f.path(&intent);
        let bytes = fs::read(&marker_path).unwrap();
        // Leave old DB untouched. Some current registrations no longer
        // resolve the original marker, and a new ID can address the same root.
        let id = match mode {
            "removed-space" => {
                fs::write(
                    f.project.join(".svode/config.json"),
                    r#"{"name":"Project"}"#,
                )
                .unwrap();
                f.project_id.clone()
            }
            "retargeted-space" => {
                fs::create_dir_all(f.project.join("replacement/.svode")).unwrap();
                fs::write(
                    f.project.join("replacement/.svode/config.json"),
                    r#"{"name":"Replacement"}"#,
                )
                .unwrap();
                fs::write(
                    f.project.join(".svode/config.json"),
                    r#"{"name":"Project","spaces":[{"id":"child","path":"replacement"}]}"#,
                )
                .unwrap();
                f.project_id.clone()
            }
            _ => {
                registry::remove(&f.config, &f.project_id).unwrap();
                let id = Uuid::new_v4().to_string();
                registry::add(&f.config, &id, f.project.to_str().unwrap()).unwrap();
                id
            }
        };
        let startup = StartupFixture::restart(f, id).await;
        assert!(
            !startup
                .runtime
                .observe_startup_project(&startup.address)
                .await
                .unwrap_or(false)
        );
        startup.assert_fenced().await;
        assert_eq!(fs::read(marker_path).unwrap(), bytes);
        assert_eq!(
            startup
                .owner
                .routine_discovery_inventory(&startup.host)
                .unwrap()[0]
                .intent_id(),
            marker.intent_id()
        );
        assert!(database_path(&startup.project.join("child")).is_file());
        if mode == "retargeted-space" {
            assert!(!database_path(&startup.project.join("replacement")).exists());
        }
    }
}

#[tokio::test]
async fn startup_recovery_missing_or_corrupt_anchor_store_is_not_empty() {
    for mode in ["anchor", "missing-child-db", "corrupt-child-db"] {
        let f = Fixture::new().await;
        let id = f.project_id.clone();
        let config = f.config.clone();
        let project = f.project.clone();
        // Close the old owner first, then mutate only the owned fixture.
        let startup = StartupFixture::restart_with(f, id, || match mode {
            "anchor" => fs::remove_file(integrity_anchor(&config)).unwrap(),
            "missing-child-db" => fs::remove_file(database_path(&project.join("child"))).unwrap(),
            _ => fs::write(database_path(&project.join("child")), b"not sqlite").unwrap(),
        })
        .await;
        assert!(
            startup
                .runtime
                .observe_startup_project(&startup.address)
                .await
                .is_err()
        );
        startup.assert_fenced().await;
        if mode == "missing-child-db" {
            assert!(!database_path(&project.join("child")).exists());
        }
    }
}

#[tokio::test]
async fn startup_recovery_unmarked_run_and_pending_remote_intent_are_read_as_blockers() {
    use svode_core::routines::automatic_admission::{
        PrepareRemoteResult, pending_remote_claims, permit_remote_cas, prepare_remote_automatic,
    };
    for mode in ["admitted", "prepared", "submitted-intent"] {
        let f = Fixture::new().await;
        let id = f.project_id.clone();
        let pool = f.root_pool().await;
        if mode == "admitted" {
            let admission = f.admission(false, true);
            let definition = RoutineDefinition {
                name: None,
                description: None,
                enabled: Some(true),
                trigger: RoutineTrigger::Manual,
                action: RoutineAction::RunAgent {
                    executor: "actor".into(),
                },
                body: "Fixture".into(),
            };
            let result = admit_run(
                &pool,
                NewAdmittedRoutineRun {
                    routine_run_id: "prior-unmarked",
                    routine_id: "routine",
                    definition_fingerprint: "fixture",
                    definition: &definition,
                    admission: &admission,
                    operation_key: None,
                    launch_id: Some("prior-unmarked-launch"),
                    accepted_at: fixture_time(),
                },
            )
            .await
            .unwrap();
            assert!(matches!(result, RoutineRunAdmitResult::Admitted(_)));
        } else {
            let mut admission = f.admission(false, false);
            admission.owner.kind = RoutineOwnerKind::Collection;
            admission.owner.owner_path = "tasks".into();
            admission.trigger = RoutineExecutionTrigger::Event {
                event: CollectionEvent::ItemCreated,
                entry_path: "tasks/Item.md".into(),
            };
            let definition = RoutineDefinition {
                name: None,
                description: None,
                enabled: Some(true),
                trigger: RoutineTrigger::Event {
                    event: CollectionEvent::ItemCreated,
                    match_: None,
                },
                action: RoutineAction::UpdateProperties {
                    target: RoutineActionTarget::TriggerItem,
                    set: std::collections::BTreeMap::from([(
                        "status".into(),
                        serde_json::json!("Done"),
                    )]),
                },
                body: String::new(),
            };
            let fingerprint = execution_fingerprint(&definition);
            // Actual valid recorded event and core remote preparation. No
            // remote service or action is contacted in this startup fixture.
            let item = IndexedItemSnapshot {
                repository_path: f.project.to_string_lossy().into_owned(),
                collection_path: "tasks".into(),
                item_path: "tasks/Item.md".into(),
                title: "Item".into(),
                fields: Default::default(),
                created: fixture_time().to_rfc3339(),
                updated: fixture_time().to_rfc3339(),
            };
            let payload = CollectionEventPayload {
                repository_path: item.repository_path.clone(),
                collection_path: item.collection_path.clone(),
                item_path: item.item_path.clone(),
                event_type: CollectionEvent::ItemCreated.as_str().into(),
                property_key: None,
                old_value: None,
                new_value: None,
                old_item: None,
                new_item: Some(item),
                observed_at: fixture_time().to_rfc3339(),
                source_kind: "managed".into(),
                origin: Some("managed".into()),
                routine_run_id: None,
                lineage_depth: 0,
                execution_run_id: None,
            };
            sqlx::query("INSERT INTO routine_event_queue (queue_key,event_key,owner_path,routine_id,definition_fingerprint,event_type,entry_path,payload_json,observed_at,state) VALUES ('prior','prior','tasks','routine',?,?,'tasks/Item.md',?,?,'pending')")
                .bind(&fingerprint).bind(CollectionEvent::ItemCreated.as_str())
                .bind(serde_json::to_string(&payload).unwrap()).bind(fixture_time().to_rfc3339()).execute(&pool).await.unwrap();
            let request = AutomaticAdmission::new(
                "fixture-repo",
                AutomaticCoordination::Event {
                    queue_key: "prior".into(),
                    event_key: "prior".into(),
                },
                NewAdmittedRoutineRun {
                    routine_run_id: "prior-run",
                    routine_id: "routine",
                    definition_fingerprint: &fingerprint,
                    definition: &definition,
                    admission: &admission,
                    operation_key: None,
                    launch_id: None,
                    accepted_at: fixture_time(),
                },
            )
            .unwrap();
            let attempt: RoutineClaimAttempt = serde_json::from_value(serde_json::json!({
                "repository_id": request.repository_id(), "routine_id": request.routine_id(),
                "payload": {
                    "run_key": request.run_key(), "definition_hash": request.definition_fingerprint(),
                    "claimed_by": "fixture-owner", "claimed_at": fixture_time().timestamp(),
                    "attempt_id": Uuid::new_v4()
                },
            })).unwrap();
            assert!(matches!(
                prepare_remote_automatic(&pool, &request, &attempt)
                    .await
                    .unwrap(),
                PrepareRemoteResult::Prepared
            ));
            if mode == "submitted-intent" {
                assert!(
                    permit_remote_cas(&pool, &attempt, admission.runtime)
                        .await
                        .unwrap()
                        .is_some()
                );
            }
            assert_eq!(
                pending_remote_claims(&pool).await.unwrap()[0].may_have_submitted,
                mode == "submitted-intent"
            );
        }
        drop(pool);
        assert!(f.inventory().unwrap().is_empty());
        let startup = StartupFixture::restart(f, id).await;
        assert!(
            !startup
                .runtime
                .observe_startup_project(&startup.address)
                .await
                .unwrap()
        );
        startup.assert_fenced().await;
        assert!(
            startup
                .owner
                .routine_discovery_inventory(&startup.host)
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn startup_recovery_partial_scan_space_retarget_refuses_publication() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let startup = StartupFixture::restart(f, id).await;
    let key = IndexKey::Space {
        project: startup.project.clone(),
        space_id: "child".into(),
    };
    let child = startup.project.join("child");
    let guard = startup
        .runtime
        .routines()
        .hold_startup_discovery_store(&key, &child)
        .await
        .unwrap();
    let mut observation = Box::pin(startup.runtime.observe_startup_project(&startup.address));
    // The real per-store guard keeps the initial read suspended before the
    // cut. Change only the fixture registration while that read is pending.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), &mut observation)
            .await
            .is_err()
    );
    fs::write(
        startup.project.join(".svode/config.json"),
        r#"{"name":"Project"}"#,
    )
    .unwrap();
    drop(guard);
    assert!(observation.await.is_err());
    startup.assert_fenced().await;
}

#[tokio::test]
async fn startup_recovery_logical_retarget_and_known_unrelated_orphan() {
    for retarget_id in [true, false] {
        let mut f = Fixture::new().await;
        let original = f.project.clone();
        let intent = RoutineDiscoveryIntent::generate();
        let marker = f
            .prepare(&intent, "prior", &f.admission(false, true))
            .await
            .unwrap();
        let marker_path = f.path(&intent);
        let bytes = fs::read(&marker_path).unwrap();

        // A distinct current registered project with an actual existing,
        // verified clean DB. Do not reopen the old root from marker hashes.
        let replacement = original.with_file_name("replacement-project");
        fs::create_dir_all(replacement.join(".svode")).unwrap();
        fs::write(
            replacement.join(".svode/config.json"),
            r#"{"name":"Replacement"}"#,
        )
        .unwrap();
        let replacement_id = registry::register(&f.config, &replacement).unwrap();
        let lease = f.owner.claim_project(&replacement).unwrap();
        f.runtime
            .open_claimed_project(&NoEffects, &replacement, lease)
            .await
            .unwrap();
        f.runtime.await_index_tasks().await;
        f.runtime
            .routines()
            .prepare_verified_initial(&IndexKey::Root(replacement.clone()), &replacement)
            .await
            .unwrap();
        registry::remove(&f.config, &f.project_id).unwrap();
        let id = if retarget_id {
            registry::remove(&f.config, &replacement_id).unwrap();
            registry::add(&f.config, &f.project_id, replacement.to_str().unwrap()).unwrap();
            f.project_id.clone()
        } else {
            replacement_id
        };
        f.project = replacement;
        let startup = StartupFixture::restart(f, id).await;
        let clean = startup
            .runtime
            .observe_startup_project(&startup.address)
            .await
            .unwrap();
        assert_eq!(clean, !retarget_id);
        if retarget_id {
            startup.assert_fenced().await;
        } else {
            let current = startup.lifecycle.admit(startup.operation("git")).unwrap();
            drop(current);
            assert!(!startup.lifecycle.stop_if_idle());
            assert!(
                !startup
                    .lifecycle
                    .stop_for_update(Some(&startup.lifecycle.status().confirmation))
            );
        }
        assert_eq!(fs::read(marker_path).unwrap(), bytes);
        assert_eq!(
            startup
                .owner
                .routine_discovery_inventory(&startup.host)
                .unwrap()[0]
                .intent_id(),
            marker.intent_id()
        );
        assert!(database_path(&original).is_file());
    }
}

#[tokio::test]
async fn startup_recovery_changed_store_or_anchor_after_clean_cut_cannot_authorize_work_or_release()
{
    for loss in ["store", "anchor"] {
        let f = Fixture::new().await;
        let id = f.project_id.clone();
        let startup = StartupFixture::restart(f, id).await;
        assert!(
            startup
                .runtime
                .observe_startup_project(&startup.address)
                .await
                .unwrap()
        );
        if loss == "store" {
            fs::remove_file(database_path(&startup.project.join("child"))).unwrap();
        } else {
            fs::remove_file(integrity_anchor(startup.host.config_dir())).unwrap();
        }
        startup.assert_fenced().await;
        assert!(
            startup
                .runtime
                .observe_startup_project(&startup.address)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn startup_recovery_current_marked_work_is_not_historical_inventory() {
    use crate::lifecycle::Work;
    let f = Fixture::new().await;
    let mut admission = f.admission(false, true);
    let id = f.project_id.clone();
    let startup = StartupFixture::restart(f, id).await;
    assert!(
        startup
            .runtime
            .observe_startup_project(&startup.address)
            .await
            .unwrap()
    );
    startup.open_clean().await;
    admission.runtime.instance_id = startup.host.identity().instance_id;
    admission.initiator = RoutineRunInitiator::Explicit {
        caller: startup.host.identity().owner(),
    };
    let lease = startup.owner.claim_project(&startup.project).unwrap();
    let scope = RoutineBootScope {
        project_id: admission.project_id.clone(),
        owner: admission.owner.clone(),
        runtime: admission.runtime,
        routine_id: "routine".into(),
        routine_run_id: "current".into(),
        launch_id: "current-launch".into(),
    };
    let (_, physical) = resolve_registered_routine_source(
        &startup.host,
        &startup.owner,
        &lease,
        &scope.project_id,
        scope.runtime.machine_id,
        &scope.owner,
    )
    .unwrap();
    admission.boot_witness = RoutineBootWitness::new_bound(
        scope.clone(),
        fixture_boot(scope.runtime.machine_id),
        physical,
    );
    let definition = RoutineDefinition {
        name: Some("Routine".into()),
        description: None,
        enabled: Some(true),
        trigger: RoutineTrigger::Manual,
        action: RoutineAction::RunAgent {
            executor: "actor".into(),
        },
        body: "Fixture".into(),
    };
    let new_run = || NewAdmittedRoutineRun {
        routine_run_id: "current",
        routine_id: "routine",
        definition_fingerprint: "fixture",
        definition: &definition,
        admission: &admission,
        operation_key: None,
        launch_id: Some(&scope.launch_id),
        accepted_at: fixture_time(),
    };
    // The actual current owner's one Work/claim, retained before its marker,
    // is not misclassified as prior startup evidence on the next admission.
    let work = Work::AgentTurn {
        agent: "scripted".into(),
        session: None,
        cwd: startup.project.clone(),
    };
    let accepted = startup
        .lifecycle
        .admit_in_project(work.clone(), Some(startup.address.clone()))
        .unwrap();
    let protection = startup
        .lifecycle
        .protect_routine_work(
            &accepted,
            &startup.address,
            &work,
            &lease,
            &startup.project,
            &scope,
            admission.execution_scope_id.unwrap(),
        )
        .unwrap();
    let intent = RoutineDiscoveryIntent::generate();
    let marker = startup
        .owner
        .prepare_routine_discovery(&startup.host, &lease, &startup.runtime, &intent, &new_run())
        .await
        .unwrap();
    let pool = startup
        .runtime
        .routines()
        .reopen_current_verified(&IndexKey::Root(startup.project.clone()), &startup.project)
        .await
        .unwrap();
    assert!(matches!(
        admit_run(&pool, new_run()).await.unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    drop(accepted);
    drop(protection);
    let ordinary = startup.lifecycle.admit(startup.operation("git")).unwrap();
    drop(ordinary);
    assert_eq!(startup.lifecycle.status().work.len(), 1);
    assert!(
        !startup
            .lifecycle
            .stop_for_update(Some(&startup.lifecycle.status().confirmation))
    );
    assert_eq!(
        startup
            .owner
            .routine_discovery_inventory(&startup.host)
            .unwrap()[0]
            .intent_id(),
        marker.intent_id()
    );
}

#[path = "routine_startup_acp_recovery_tests.rs"]
mod startup_acp_recovery;

#[path = "routine_startup_remote_recovery_tests.rs"]
mod startup_remote_recovery;

#[tokio::test]
async fn startup_property_recovery_unbound_old_marker_never_promoted() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let intent = RoutineDiscoveryIntent::generate();
    let marker = admit_marker_property(&f, &intent, "legacy-property").await;
    assert!(marker.property_owner_boot_witness().is_none());
    let before = read_run_by_id(&f.root_pool().await, "legacy-property")
        .await
        .unwrap()
        .unwrap();
    let path = f.path(&intent);
    let bytes = fs::read(&path).unwrap();
    let startup = StartupFixture::restart(f, id).await;
    let changed = fixture_boot(startup.host.identity().machine.id);
    assert!(
        startup
            .runtime
            .recover_startup_property_with_test_observation(&startup.address, &|| Ok(changed))
            .await
            .is_err()
    );
    let pool = startup.inspect_pool().await;
    assert_eq!(
        read_run_by_id(&pool, "legacy-property")
            .await
            .unwrap()
            .unwrap(),
        before
    );
    assert_eq!(fs::read(path).unwrap(), bytes);
    startup.assert_fenced().await;
}

#[path = "routine_complete_startup_tests.rs"]
mod complete_startup;
