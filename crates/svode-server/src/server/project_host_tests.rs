use std::fs;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_core::project::{registry, scaffold};
use svode_core::routines::storage::database_path;
use svode_protocol::{
    RequestAddress, RuntimeError,
    routing::names::{LIST_LOCAL_PROJECTS_OPERATION, OPEN_OPERATION, STOP_OPERATION},
};
use svode_runtime::channel::{
    ChannelClient, ChannelError, ChannelResources, serve_channel_with_registry,
};
use svode_runtime::lifecycle::Work;
use svode_runtime::local::{self, LocalError, LocalOwner, LocalStart, Placement};

use super::*;
use crate::server::{
    access::{CallerAuthority, ProjectAccess},
    connection::ClientPlacement,
    foreground_spec, hello,
};

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn fenced(result: Result<Value, ChannelError>) {
    assert!(
        matches!(result, Err(ChannelError::Operation(RuntimeError::Operation { ref code, .. })) if code == "project_startup_unverified"),
        "{result:?}"
    );
}

#[tokio::test]
async fn prepared_server_placement_retains_elected_owner_and_initial_fence() {
    tokio::time::timeout(Duration::from_secs(40), async {
        // Short path for the real native Unix socket (including macOS).
        let fixture = tempfile::Builder::new().prefix("sv-prepared-").tempdir_in("/tmp").unwrap();
        let config = fixture.path().join("config");
        let data = fixture.path().join("data");
        let project = fixture.path().join("project");
        svode_core::runtime::device::create_config_dir(&config).unwrap();
        fs::create_dir(&data).unwrap();
        scaffold::scaffold(&project, "Prepared", "", "", scaffold::Storage::Own).unwrap();
        let project = project.canonicalize().unwrap();
        registry::add(&config, "prepared", project.to_str().unwrap()).unwrap();
        let registry_file = registry::file(&config);
        let registry_before = fs::read(&registry_file).unwrap();
        let root_config = project.join(".svode/config.json");
        let config_before = fs::read(&root_config).unwrap();
        let routine_db = database_path(&project);
        let index_db = project.join(".svode/index.db");
        assert!(!routine_db.exists());
        assert!(!index_db.exists());

        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let LocalStart::Serve(listener) = local::start_or_connect(host.clone()).await.unwrap() else {
            panic!("fresh isolated installation must elect the real listener");
        };
        let guarantees = foreground_spec(vec![]).guarantees;
        let address = host.local_project_address("prepared".into());
        let owner = listener.owner();
        assert_eq!(owner.identity().placement, Placement::Standalone);
        assert_eq!(owner.identity().instance_id, host.identity().instance_id);
        let foreign_host = Arc::new(RuntimeHost::open(&config).unwrap());
        assert!(ProjectPlacement::prepared_startup_recovery(&listener, foreign_host.clone(), &data, guarantees).is_err());
        let (placement, lifecycle) = ProjectPlacement::prepared_startup_recovery(&listener, host.clone(), &data, guarantees).unwrap();
        assert!(Arc::ptr_eq(&placement.runtime_handle(), &host));
        assert!(placement.projects().routines().is_protected());
        assert!(!placement.projects().owns_project(&project));
        assert!(!routine_db.exists());
        assert!(!index_db.exists());
        assert!(local::server_lease_held(&config).await.unwrap());
        let access = ProjectAccess::new(placement.clone(), owner.clone());

        // Bind the existing server ClientPlacement routes to the exact
        // returned Lifecycle over the authenticated native listener. The
        // test does not select the prepared constructor in production serve.
        let io = local::connect(&config).await.unwrap();
        let (accepted_io, caller) = listener.accept().await.unwrap();
        let server = tokio::spawn({
            let placement = placement.clone();
            let lifecycle = lifecycle.clone();
            let access = access.clone();
            let host = host.clone();
            async move {
                serve_channel_with_registry(
                    accepted_io,
                    &host,
                    &caller,
                    |subscriber, owner_device| {
                        assert!(owner_device.is_none());
                        ClientPlacement::registry(
                            placement.clone(),
                            subscriber,
                            lifecycle,
                            Some(access.clone()),
                            Some(access),
                            CallerAuthority::Local,
                            caller.identity().device_id.to_string(),
                            caller.identity(),
                        ).with_project_catalogue(host.clone())
                    },
                    "prepared-server-fixture",
                    |_, _, entry| placement.serves(Path::new(&entry.path)),
                    ChannelResources {
                        signals: Some(placement.signals()),
                        streams: Some(&placement),
                        allow_owner_devices: true,
                    },
                ).await.unwrap();
            }
        });
        let client = ChannelClient::connect(io, hello()).await.unwrap();
        assert_eq!(client.hello().instance_id, owner.identity().instance_id);
        let list = client.call(RequestAddress::Host, LIST_LOCAL_PROJECTS_OPERATION, Map::new()).await.unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["id"], "prepared");
        // The ordinary keyed open route must not initialize this project
        // while the installation's startup inventory is unknown.
        fenced(client.call_keyed(RequestAddress::Host, OPEN_OPERATION, object(json!({"path": project})), client.operation_key()).await);
        assert!(!placement.serves(&project));
        assert!(!index_db.exists());
        assert!(!routine_db.exists());

        // Recovery-only retention is not ordinary project service. Keep
        // the real native claim without opening either index or store.
        placement.projects().claim_startup_project(&address).await.unwrap();
        assert!(!placement.serves(&project));
        assert!(placement.projects().owns_project(&project));
        assert_eq!(owner.project_owner(&project).unwrap(), Some(owner.identity()));
        assert!(access.open_startup_project(&project, owner.claim_project(&project).unwrap()).await.is_err());
        assert!(!placement.serves(&project));
        assert!(!index_db.exists());
        let key = IndexKey::Root(project.clone());
        assert!(placement.projects().routines().get_or_create(&key, &project).await.is_err());
        assert!(!routine_db.exists());

        // Only the verified catalogue remains available. A metadata
        // operation could open a short session and update derived files.
        let project_scope = RequestAddress::Project { project: address.clone() };
        let read = client.call(RequestAddress::Host, "read_host_project_snapshot", object(json!({"address": address}))).await.unwrap();
        assert_eq!(read["projectRestriction"], "unverified");
        assert_eq!(read["status"], "broken");
        assert!(client.call(project_scope.clone(), "list_spaces", Map::new()).await.is_err());
        fenced(client.call(project_scope, "navigation_forget", object(json!({"keys": []}))).await);
        let scope = RequestAddress::Space { project: address.clone(), space_id: None };
        assert!(client.call(scope.clone(), "get_space_config", Map::new()).await.is_err());
        assert!(client.call(scope, "save_space_config", object(json!({"configData": {"name": "Must not be written"}}))).await.is_err());
        assert!(matches!(
            placement.admit_runtime_work(&project, "background_sync"),
            Err(RuntimeError::Operation { ref code, .. }) if code == "project_startup_unverified"
        ));
        assert!(matches!(
            lifecycle.admit_in_project(Work::AgentTurn { agent: "fixture".into(), session: None, cwd: project.clone() }, Some(address.clone())),
            Err(RuntimeError::Operation { ref code, .. }) if code == "project_startup_unverified"
        ));
        assert!(placement.projects().hold_project(&project).is_none());
        assert!(placement.projects().hold_repository(&project).is_none());
        let deletion = client.call(RequestAddress::Host, "delete_project", object(json!({"id": address.project_id, "hostAddress": address, "deleteFiles": false}))).await;
        assert!(matches!(deletion, Err(ChannelError::Operation(RuntimeError::Operation { ref code, .. })) if code == "path_not_accessible"), "{deletion:?}");

        let status = local::control::status(&client).await.unwrap();
        assert_eq!(status, lifecycle.status());
        assert_eq!(status, placement.0.lifecycle.status());
        assert!(status.work.is_empty()); // Startup protection is not Work.
        assert!(!status.stopping);
        fenced(client.call(RequestAddress::Host, STOP_OPERATION, object(json!({"confirmation": status.confirmation}))).await);
        assert!(lifecycle.has_pending_work());
        assert!(!lifecycle.stop_if_idle());
        assert!(!lifecycle.stop_for_update(Some(&status.confirmation)));
        assert!(!lifecycle.status().stopping);
        assert!(lifecycle.status().work.is_empty());

        placement.projects().close_project(&placement, &project, false).await;
        placement.projects().close_all(&placement).await;
        assert!(placement.projects().owns_project(&project));
        let embedded = LocalOwner::embedded(&foreign_host).unwrap();
        assert!(matches!(embedded.claim_project(&project), Err(LocalError::ProjectOwned(actual)) if actual == owner.identity()));
        assert_eq!(fs::read(&registry_file).unwrap(), registry_before);
        assert_eq!(fs::read(&root_config).unwrap(), config_before);
        assert!(!index_db.exists());
        assert!(!routine_db.exists());
        client.close().await.unwrap();
        server.await.unwrap();
        // No product shutdown or successful fence release is implied by
        // dropping this isolated fixture at the end of the test.
    }).await.expect("bounded elected server prepared placement fixture");
}

struct RecoveryClaimFixture {
    _fixture: tempfile::TempDir,
    config: PathBuf,
    project: PathBuf,
    replacement: PathBuf,
    alias: PathBuf,
    host: Arc<RuntimeHost>,
    listener: Box<local::LocalListener>,
    placement: ProjectPlacement,
    access: ProjectAccess,
    lifecycle: svode_runtime::lifecycle::Lifecycle,
}

impl RecoveryClaimFixture {
    async fn new() -> Self {
        Self::new_in(Path::new("/tmp")).await
    }

    // The process-restart test retains its isolated fixture under an
    // outer test-owned temporary directory across the old owner's exit.
    async fn new_in(parent: &Path) -> Self {
        Self::new_with_guarantees(parent, foreground_spec(vec![]).guarantees).await
    }

    async fn new_with_guarantees(
        parent: &Path,
        guarantees: svode_runtime::lifecycle::Guarantees,
    ) -> Self {
        Self::new_with_config_relative(parent, guarantees, Path::new("config")).await
    }

    async fn new_with_config_relative(
        parent: &Path,
        guarantees: svode_runtime::lifecycle::Guarantees,
        config_relative: &Path,
    ) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::Builder::new()
            .prefix("sv-claim-")
            .tempdir_in(parent)
            .unwrap();
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let config = base.join(config_relative);
        let data = base.join("data");
        let project = base.join("project");
        let replacement = base.join("replacement");
        let alias = base.join("alias");

        svode_core::runtime::device::create_config_dir(&config).unwrap();
        svode_core::runtime::device::create_config_dir(&data).unwrap();
        for root in [&project, &replacement] {
            scaffold::scaffold(root, "Unopened", "", "", scaffold::Storage::Own).unwrap();
            fs::set_permissions(root.join(".svode"), fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::os::unix::fs::symlink(&project, &alias).unwrap();
        registry::add(&config, "unopened", alias.to_str().unwrap()).unwrap();
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let LocalStart::Serve(listener) = local::start_or_connect(host.clone()).await.unwrap()
        else {
            panic!("fresh isolated installation must elect the real listener");
        };
        let (placement, lifecycle) =
            ProjectPlacement::prepared_startup_recovery(&listener, host.clone(), &data, guarantees)
                .unwrap();
        let access = ProjectAccess::new(placement.clone(), listener.owner().clone());
        Self {
            _fixture: fixture,
            config,
            project,
            replacement,
            alias,
            host,
            listener,
            placement,
            access,
            lifecycle,
        }
    }

    async fn assert_unopened(&self, root: &Path) {
        assert!(!self.placement.serves(root));
        assert!(self.placement.projects().project_for_path(root).is_none());
        assert!(
            !self
                .placement
                .projects()
                .index()
                .is_project_open(root)
                .await
        );
        assert!(
            self.placement
                .projects()
                .index()
                .project_roots()
                .await
                .is_empty()
        );
        assert!(!root.join(".svode/index.db").exists());
        assert!(!database_path(root).exists());
        assert!(self.lifecycle.status().work.is_empty());
    }
}

#[tokio::test]
async fn prepared_server_recovery_claim_only_retains_registered_unopened_project() {
    let f = RecoveryClaimFixture::new().await;
    let owner = f.listener.owner();
    let projects = f.placement.projects();
    let address = f.host.local_project_address("unopened".into());
    let other = f.host.local_project_address("unselected".into());
    registry::add(&f.config, "unselected", f.replacement.to_str().unwrap()).unwrap();
    let missing = f.project.with_file_name("missing");
    registry::add(&f.config, "missing", missing.to_str().unwrap()).unwrap();
    let registry_before = fs::read(registry::file(&f.config)).unwrap();
    let config_before = fs::read(f.project.join(".svode/config.json")).unwrap();
    assert!(!projects.owns_project(&f.project));
    f.assert_unopened(&f.project).await;

    // Only the address from the elected host registry is supplied. Concurrent
    // exact retries preserve the same canonical physical owner.
    let (first, second) = tokio::join!(
        projects.claim_startup_project(&address),
        projects.claim_startup_project(&address)
    );
    first.unwrap();
    second.unwrap();
    assert!(projects.owns_project(&f.project));
    assert!(!projects.owns_project(&f.alias));
    assert_eq!(
        owner.project_owner(&f.alias).unwrap(),
        Some(owner.identity())
    );
    f.assert_unopened(&f.project).await;
    assert!(!projects.owns_project(&f.replacement));
    projects.claim_startup_project(&other).await.unwrap();
    assert!(projects.owns_project(&f.replacement));
    f.assert_unopened(&f.replacement).await;
    // An unrelated unavailable registration cannot make the actual
    // readable claims ineligible for recovery-only retention. It remains
    // unknown for the complete inventory and cannot be created or opened.
    assert!(
        projects
            .claim_startup_project(&f.host.local_project_address("missing".into()))
            .await
            .is_err()
    );
    assert!(!missing.exists());
    assert!(f.lifecycle.has_pending_work());
    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    // After removing this unrelated entry explicitly in the fixture, all
    // registrations are readable but the startup continuity is still
    // unknown. The ordinary open below is denied by that existing gate.
    registry::remove(&f.config, "missing").unwrap();
    let registry_before = fs::read(registry::file(&f.config)).unwrap();

    assert!(
        projects
            .routines()
            .get_or_create(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .is_err()
    );
    let claim = owner.claim_project(&f.project).unwrap();
    // Neither a provisioning claim nor even the old prepared direct open
    // may convert this retained startup claim into an ordinary writer while
    // discovery is unknown. The keyed normal open is gated by Lifecycle.
    assert!(
        projects
            .preparation_claim(&f.project, claim.clone())
            .is_err()
    );
    assert!(
        ProjectAccess::new(f.placement.clone(), owner.clone())
            .open_startup_project(&f.project, claim)
            .await
            .is_err()
    );
    assert!(
        f.placement
            .admit_runtime_work(&f.project, "ordinary_open")
            .is_err()
    );
    assert!(projects.hold_project(&f.project).is_none());
    assert!(projects.hold_repository(&f.project).is_none());
    assert!(!f.lifecycle.stop_if_idle());
    projects
        .close_project(&f.placement, &f.project, false)
        .await;
    projects.close_all(&f.placement).await;
    assert!(projects.owns_project(&f.project));
    let embedded_host = RuntimeHost::open(&f.config).unwrap();
    let embedded = LocalOwner::embedded(&embedded_host).unwrap();
    assert!(matches!(
        embedded.claim_project(&f.project),
        Err(LocalError::ProjectOwned(actual)) if actual == owner.identity()
    ));
    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    assert_eq!(
        fs::read(f.project.join(".svode/config.json")).unwrap(),
        config_before
    );
    f.assert_unopened(&f.project).await;
    f.assert_unopened(&f.replacement).await;
}

#[tokio::test]
async fn prepared_server_recovery_claim_refuses_ambiguity_foreign_owner_and_retarget() {
    let f = RecoveryClaimFixture::new().await;
    let owner = f.listener.owner();
    let projects = f.placement.projects();
    let address = f.host.local_project_address("unopened".into());

    let mut foreign_address = address.clone();
    foreign_address.machine_id = f.host.identity().instance_id;
    assert_ne!(foreign_address.machine_id, address.machine_id);
    assert!(
        projects
            .claim_startup_project(&foreign_address)
            .await
            .is_err()
    );
    let unknown = f.host.local_project_address("not-registered".into());
    assert!(projects.claim_startup_project(&unknown).await.is_err());

    // A second spelling of the same physical directory or an ambiguous
    // logical address cannot establish any recovery claim.
    registry::add(&f.config, "alias", f.project.to_str().unwrap()).unwrap();
    assert!(projects.claim_startup_project(&address).await.is_err());
    assert!(!projects.owns_project(&f.project));
    registry::remove(&f.config, "alias").unwrap();
    registry::mutate(&f.config, |registry| {
        registry.spaces.push(registry::RegistryEntry::new(
            "unopened",
            f.replacement.to_str().unwrap(),
        ));
    })
    .unwrap();
    assert!(projects.claim_startup_project(&address).await.is_err());
    assert!(!projects.owns_project(&f.project));
    registry::remove(&f.config, "unopened").unwrap();
    registry::add(&f.config, "unopened", f.alias.to_str().unwrap()).unwrap();

    let foreign_host = RuntimeHost::open(&f.config).unwrap();
    let foreign = LocalOwner::embedded(&foreign_host).unwrap();
    let foreign_claim = foreign.claim_project(&f.project).unwrap();
    assert!(matches!(
        projects.claim_startup_project(&address).await,
        Err(local::ProjectStartupError::Ownership(LocalError::ProjectOwned(actual)))
            if actual == foreign.identity()
    ));
    assert!(!projects.owns_project(&f.project));
    drop(foreign_claim);

    projects.claim_startup_project(&address).await.unwrap();
    // Even if the original registered spelling has not changed, a different
    // current physical target is not the retained recovery source.
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    assert!(projects.claim_startup_project(&address).await.is_err());
    assert!(
        projects
            .open_claimed_project(
                &f.placement,
                &f.replacement,
                owner.claim_project(&f.replacement).unwrap()
            )
            .await
            .is_err()
    );
    assert!(!projects.owns_project(&f.replacement));
    assert!(projects.owns_project(&f.project));

    // Removed and re-registered under a different logical ID is not the
    // original source either. The actual original claim stays retained.
    registry::remove(&f.config, "unopened").unwrap();
    assert!(projects.claim_startup_project(&address).await.is_err());
    registry::add(&f.config, "new-id", f.project.to_str().unwrap()).unwrap();
    assert!(
        projects
            .claim_startup_project(&f.host.local_project_address("new-id".into()))
            .await
            .is_err()
    );
    assert_eq!(
        owner.project_owner(&f.project).unwrap(),
        Some(owner.identity())
    );
    assert!(f.lifecycle.has_pending_work());
    assert!(f.lifecycle.status().work.is_empty());
    f.assert_unopened(&f.project).await;
    f.assert_unopened(&f.replacement).await;
}

#[tokio::test]
async fn complete_startup_actual_prepared_server_retains_claims_but_never_bootstraps_or_serves() {
    use svode_runtime::project_runtime::StartupRecoveryState;

    let f = RecoveryClaimFixture::new().await;
    registry::add(&f.config, "second", f.replacement.to_str().unwrap()).unwrap();
    let registry_before = fs::read(registry::file(&f.config)).unwrap();
    let other_host = RuntimeHost::open(&f.config).unwrap();
    let foreign = LocalOwner::embedded(&other_host).unwrap();
    let foreign_claim = foreign.claim_project(&f.replacement).unwrap();
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_eq!(report.state, StartupRecoveryState::Blocked);

    assert_eq!(report.projects.len(), 2);
    assert!(f.placement.projects().startup_allows_path(&f.project));
    assert!(!f.placement.projects().startup_allows_path(&f.replacement));
    assert!(f.placement.projects().owns_project(&f.project));
    assert!(!f.placement.projects().owns_project(&f.replacement));
    assert_eq!(
        f.listener.owner().project_owner(&f.replacement).unwrap(),
        Some(foreign.identity())
    );
    f.assert_unopened(&f.project).await;
    f.assert_unopened(&f.replacement).await;
    assert!(f.lifecycle.has_pending_work());
    assert!(!f.lifecycle.stop_if_idle());
    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    drop((foreign_claim, foreign));

    // The registry remains mandatory on retry.
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean);
    assert!(f.placement.projects().owns_project(&f.replacement));
    fs::remove_file(registry::file(&f.config)).unwrap();
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_eq!(report.state, StartupRecoveryState::Unknown);

    assert!(!registry::file(&f.config).exists());
    f.assert_unopened(&f.project).await;
    f.assert_unopened(&f.replacement).await;
}

#[tokio::test]
async fn complete_startup_actual_prepared_server_reads_existing_clean_and_verified_empty_installation()
 {
    use svode_core::routines::store_state::RoutineStoreState;
    use svode_runtime::project_runtime::StartupRecoveryState;

    for empty in [false, true] {
        let f = RecoveryClaimFixture::new().await;
        let owner = f.listener.owner();
        if empty {
            registry::remove(&f.config, "unopened").unwrap();
        } else {
            registry::add(&f.config, "second", f.replacement.to_str().unwrap()).unwrap();
            // Seed actual existing local stores before the prepared driver;
            // never initialize storage through that driver or an index open.
            let previous = RoutineStoreState::new();
            for root in [&f.project, &f.replacement] {
                previous
                    .get_or_create(&IndexKey::Root(root.clone()), root)
                    .await
                    .unwrap();
            }
            previous.close_all().await;
        }
        let registry_bytes = fs::read(registry::file(&f.config)).unwrap();
        let report = f.placement.recover_prepared_startup().await.unwrap();
        assert_eq!(report.state, StartupRecoveryState::Clean);

        assert_eq!(report.projects.len(), if empty { 0 } else { 2 });
        assert!(
            report
                .projects
                .iter()
                .all(|project| project.state == StartupRecoveryState::Clean)
        );
        for root in [&f.project, &f.replacement] {
            assert_eq!(f.placement.projects().owns_project(root), !empty);
            assert_eq!(
                owner.project_owner(root).unwrap(),
                (!empty).then(|| owner.identity())
            );
            assert!(!f.placement.serves(root));
            assert!(!root.join(".svode/index.db").exists());
            assert_eq!(database_path(root).exists(), !empty);
        }
        assert!(
            f.placement
                .projects()
                .index()
                .project_roots()
                .await
                .is_empty()
        );
        assert!(f.lifecycle.status().work.is_empty());
        assert!(!f.lifecycle.has_pending_work());
        assert_eq!(fs::read(registry::file(&f.config)).unwrap(), registry_bytes);
    }
}

#[path = "project_host_current_routine_tests.rs"]
mod current_routine;

#[tokio::test]
async fn protected_short_native_actual_server_placement_uses_same_host_services_without_open() {
    use svode_runtime::mcp::context::{CallerPaths, resolve_context};
    let f = RecoveryClaimFixture::new().await;
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_ne!(
        report.state,
        svode_runtime::project_runtime::StartupRecoveryState::Unknown
    );

    let outside = &f.replacement;
    let before = fs::read(registry::file(&f.config)).unwrap();
    let target = resolve_context(
        Some(&f.config),
        CallerPaths {
            project_path: Some(outside),
            caller_cwd: None,
        },
        || None,
    )
    .unwrap()
    .unwrap();
    let claim = f
        .placement
        .projects()
        .prepare_local_mcp_claim(&target)
        .await
        .unwrap();
    let request = f.placement.prepare_local_mcp_request(claim).await.unwrap();
    assert!(!request.uses_served_index());
    assert!(request.shares_services(
        f.placement.projects(),
        &f.placement.short_session_services()
    ));
    assert_eq!(request.owner_project(), outside);
    f.placement
        .projects()
        .recheck_local_mcp_request(&request)
        .await
        .unwrap();
    f.assert_unopened(outside).await;
    drop(request);
    assert_eq!(
        f.listener.owner().project_owner(outside).unwrap(),
        Some(f.listener.owner().identity())
    );
    f.placement.projects().sessions().close(outside).await;
    assert!(f.listener.owner().project_owner(outside).unwrap().is_none());
    assert_eq!(fs::read(registry::file(&f.config)).unwrap(), before);
    f.assert_unopened(outside).await;
}

#[tokio::test]
async fn local_mcp_work_native_actual_server_placement_admits_one_private_operation_without_effect()
{
    use svode_runtime::mcp::context::{CallerPaths, resolve_context};

    let f = RecoveryClaimFixture::new().await;
    f.placement.recover_prepared_startup().await.unwrap();
    let outside = &f.replacement;
    let before = fs::read(registry::file(&f.config)).unwrap();
    let target = resolve_context(
        Some(&f.config),
        CallerPaths {
            project_path: Some(outside),
            caller_cwd: None,
        },
        || None,
    )
    .unwrap()
    .unwrap();
    let claim = f
        .placement
        .projects()
        .prepare_local_mcp_claim(&target)
        .await
        .unwrap();
    let prepared = f.placement.prepare_local_mcp_request(claim).await.unwrap();
    let admitted = f.placement.admit_local_mcp_request(prepared).await.unwrap();
    assert_eq!(f.lifecycle.status(), f.placement.0.lifecycle.status());
    let work = f.lifecycle.status().work;
    assert_eq!(work.len(), 1);
    assert!(
        matches!(&work[0].work, Work::Operation { operation, address: RequestAddress::Host } if operation == "local_mcp_request")
    );
    assert!(
        !serde_json::to_string(&work)
            .unwrap()
            .contains(outside.to_str().unwrap())
    );
    assert!(f.lifecycle.admit(work[0].work.clone()).is_err());
    assert!(f.lifecycle.has_pending_work());
    assert!(!f.lifecycle.stop_if_idle());
    f.placement
        .projects()
        .recheck_admitted_local_mcp_request(&f.lifecycle, &admitted)
        .await
        .unwrap();
    assert!(!f.placement.serves(outside));
    assert!(!outside.join(".svode/index.db").exists());
    assert!(!database_path(outside).exists());
    drop(admitted);
    assert!(f.lifecycle.status().work.is_empty());
    f.placement.projects().sessions().close(outside).await;
    assert!(f.listener.owner().project_owner(outside).unwrap().is_none());
    assert_eq!(fs::read(registry::file(&f.config)).unwrap(), before);
    f.assert_unopened(outside).await;
}

#[path = "project_host_local_active_context_tests.rs"]
mod local_active_context;

async fn admitted_tool_request(
    f: &RecoveryClaimFixture,
    project: &Path,
    cwd: Option<&Path>,
) -> svode_runtime::project_sessions::AdmittedLocalMcpRequest {
    use svode_runtime::mcp::context::{CallerPaths, resolve_context};
    let target = resolve_context(
        Some(&f.config),
        CallerPaths {
            project_path: Some(project),
            caller_cwd: cwd,
        },
        || None,
    )
    .unwrap()
    .unwrap();
    let claim = f
        .placement
        .projects()
        .prepare_local_mcp_claim(&target)
        .await
        .unwrap();
    let request = f.placement.prepare_local_mcp_request(claim).await.unwrap();
    f.placement.admit_local_mcp_request(request).await.unwrap()
}

fn init_tool_repository(root: &Path) {
    // Git is the existing authority of local tool writes. This is a test
    // repository only, using repository-local author settings.
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(root)
            .status()
            .unwrap()
            .success()
    );
    for (key, value) in [
        ("user.name", "Fixture"),
        ("user.email", "fixture@example.invalid"),
    ] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["config", key, value])
                .status()
                .unwrap()
                .success()
        );
    }
}

async fn external_agent_client(
    f: &RecoveryClaimFixture,
    listener: &mut local::AgentListener,
    project: Option<&Path>,
    cwd: &Path,
) -> (ChannelClient, tokio::task::JoinHandle<()>) {
    use svode_protocol::AgentHelloContext;
    use svode_runtime::local::{Placement, connect_agent_with_context};
    let config = f.config.clone();
    let explicit = project.map(svode_core::system_path::user_facing_path);
    let cwd = svode_core::system_path::user_facing_path(cwd);
    let connecting = tokio::spawn(async move {
        connect_agent_with_context(
            &config,
            Placement::Standalone,
            "contextual-fixture",
            AgentHelloContext {
                managed_token: None,
                project_path: explicit,
                caller_cwd: Some(cwd),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    });
    let accepted = listener.accept().await.unwrap();
    let placement = f.placement.clone();
    let access = f.access.clone();
    let server = tokio::spawn(async move {
        placement
            .serve_contextual_prepared_agent(accepted, access)
            .await
            .unwrap()
    });
    (connecting.await.unwrap(), server)
}

#[tokio::test]
async fn contextual_external_mcp_reads_an_unregistered_explicit_project() {
    let f = RecoveryClaimFixture::new().await;
    f.placement.recover_prepared_startup().await.unwrap();
    init_tool_repository(&f.replacement);
    fs::write(
        f.replacement.join("needle.md"),
        "---\ntitle: Needle\n---\nExplicit project\n",
    )
    .unwrap();
    let mut listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let (client, server) =
        external_agent_client(&f, &mut listener, Some(&f.replacement), &f.project).await;
    let catalogue = client.agent_catalogue().await.unwrap();
    let read = catalogue
        .iter()
        .find(|tool| tool.definition["name"] == "read_page")
        .unwrap();
    let result = client
        .call(
            read.address.clone(),
            "read_page",
            json!({"path":"needle.md"}).as_object().unwrap().clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        result["structuredContent"]["page"]["body"],
        "Explicit project\n"
    );
    assert!(!f.placement.serves(&f.replacement));
    assert!(registry::find_by_path(&f.config, &f.replacement).is_err());
    assert!(!f.replacement.join(".svode/index.db").exists());
    client.close().await.unwrap();
    server.await.unwrap();
}

async fn external_tool(
    client: &ChannelClient,
    name: &str,
    args: Value,
) -> Result<Value, ChannelError> {
    let catalogue = client.agent_catalogue().await?;
    let tool = catalogue
        .iter()
        .find(|tool| tool.definition["name"] == name)
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(20),
        client.call(tool.address.clone(), name, object(args)),
    )
    .await
    .expect("topology must not reacquire its own scan lock")
}

#[tokio::test]
async fn contextual_external_mcp_create_project_preserves_session_and_host_scope() {
    let f = RecoveryClaimFixture::new().await;
    registry::remove(&f.config, "unopened").unwrap();
    assert_eq!(
        f.placement.recover_prepared_startup().await.unwrap().state,
        svode_runtime::project_runtime::StartupRecoveryState::Clean
    );
    let mut listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    for (target, folder) in [(None, "initial"), (Some(f.project.as_path()), "elsewhere")] {
        let (client, server) = external_agent_client(&f, &mut listener, target, &f.config).await;
        let new = f.project.with_file_name(folder);
        if target.is_none() {
            fs::create_dir(&new).unwrap();
        }
        let project = external_tool(&client, "create_project", json!({"path":new}))
            .await
            .unwrap();
        assert_eq!(
            project["structuredContent"]["session"]["project"],
            json!(target),
            "{project:?}"
        );
        assert!(database_path(&new).is_file());
        assert!(registry::find_by_path(&f.config, &new).is_ok());
        client.close().await.unwrap();
        server.await.unwrap();
    }
}

#[tokio::test]
async fn contextual_external_mcp_provisions_only_the_verified_project() {
    use svode_core::routines::store_state::RoutineStoreState;
    let f = RecoveryClaimFixture::new().await;
    init_tool_repository(&f.project);
    let previous = RoutineStoreState::new();
    previous
        .get_or_create(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    previous.close_all().await;
    assert_eq!(
        f.placement.recover_prepared_startup().await.unwrap().state,
        svode_runtime::project_runtime::StartupRecoveryState::Clean
    );
    let mut listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    // Explicit canonical alias wins over another valid project in cwd.
    let (client, server) =
        external_agent_client(&f, &mut listener, Some(&f.alias), &f.replacement).await;
    let args = json!({"name":"Child","folder":"child"});
    let elsewhere = f.project.with_file_name("new-project");
    for address in [
        RequestAddress::Host,
        RequestAddress::Project {
            project: f.host.local_project_address("unopened".into()),
        },
        RequestAddress::Project {
            project: f.host.local_project_address("unknown".into()),
        },
    ] {
        assert!(matches!(
            client
                .call(address, "create_space", object(args.clone()))
                .await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
    }
    assert!(!f.project.join("child").exists());
    let before = fs::read(registry::file(&f.config)).unwrap();
    let created = external_tool(&client, "create_space", args.clone())
        .await
        .unwrap();
    let space = &created["structuredContent"]["space"];
    assert_eq!(space["folder"], "child", "{created:?}");
    let child = f.project.join("child");
    assert!(database_path(&child).is_file());
    assert!(!f.replacement.join("child").exists());
    assert_eq!(fs::read(registry::file(&f.config)).unwrap(), before);
    let project = external_tool(&client, "create_project", json!({"path":elsewhere}))
        .await
        .unwrap();
    assert_eq!(
        project["structuredContent"]["session"]["project"],
        json!(f.project),
        "{project:?}"
    );
    assert!(database_path(&elsewhere).is_file());
    assert!(registry::find_by_path(&f.config, &elsewhere).is_ok());
    let list = external_tool(&client, "list_spaces", json!({}))
        .await
        .unwrap();
    assert_eq!(
        list["structuredContent"]["spaces"][1]["id"], space["id"],
        "{list:?}"
    );
    assert!(space["id"].is_string());

    // A child addressed as a standalone root cannot change the parent
    // registration or create a new source beneath the child.
    let (alias, alias_server) =
        external_agent_client(&f, &mut listener, Some(&child), &child).await;
    let denied = external_tool(&alias, "create_space", args.clone()).await;
    assert!(
        matches!(
            denied,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ),
        "{denied:?}"
    );
    assert!(!child.join("child").exists());
    alias.close().await.unwrap();
    alias_server.await.unwrap();

    // The original connection is still targeted, but its registered
    // physical source no longer agrees with the protected inventory.
    std::fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    let denied = external_tool(
        &client,
        "create_space",
        json!({"name":"Late","folder":"late"}),
    )
    .await;
    assert!(
        matches!(denied, Err(ChannelError::Operation(RuntimeError::Operation { ref code, .. })) if code == "RUNTIME_UNAVAILABLE"),
        "{denied:?}"
    );
    assert!(!f.project.join("late").exists());
    assert!(!f.replacement.join("late").exists());
    assert!(f.lifecycle.status().work.is_empty());
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn contextual_external_mcp_space_outside_home_keeps_short_ownership() {
    let f = RecoveryClaimFixture::new().await;
    registry::remove(&f.config, "unopened").unwrap();
    init_tool_repository(&f.replacement);
    assert_eq!(
        f.placement.recover_prepared_startup().await.unwrap().state,
        svode_runtime::project_runtime::StartupRecoveryState::Clean
    );
    let mut listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let (client, server) = external_agent_client(&f, &mut listener, None, &f.replacement).await;
    let before = fs::read(registry::file(&f.config)).unwrap();
    // Prime the real short cache. The creator must drain it rather than
    // retaining a read lease while waiting for exclusive topology access.
    let list = external_tool(&client, "list_spaces", json!({}))
        .await
        .unwrap();
    assert_eq!(
        list["structuredContent"]["spaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let created = external_tool(
        &client,
        "create_space",
        json!({"name":"Child","folder":"child"}),
    )
    .await
    .unwrap();
    let id = &created["structuredContent"]["space"]["id"];
    assert!(id.is_string(), "{created:?}");
    let list = external_tool(&client, "list_spaces", json!({}))
        .await
        .unwrap();
    assert_eq!(
        list["structuredContent"]["spaces"][1]["id"], *id,
        "{list:?}"
    );
    assert_eq!(fs::read(registry::file(&f.config)).unwrap(), before);
    assert!(!f.placement.serves(&f.replacement));
    assert!(!database_path(&f.replacement).exists());
    assert!(!database_path(&f.replacement.join("child")).exists());
    assert!(
        f.placement
            .projects()
            .claimed_project_for_path(&f.replacement)
            .is_none()
    );
    assert_ne!(
        f.placement
            .git_runtime()
            .require_cli()
            .unwrap()
            .exec_redacted(&f.replacement, &["rev-parse", "--verify", "HEAD"])
            .await
            .unwrap()
            .exit_code,
        0
    );
    assert!(f.lifecycle.status().work.is_empty());

    // Keep an actual short reader alive until the creator has been
    // admitted. Another valid directory at that same path must not
    // receive the write after the original reader drains.
    let reader = admitted_tool_request(&f, &f.replacement, None).await;
    let moved = f.replacement.with_file_name("original");
    let replace = async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !f.lifecycle.status().work.iter().any(|entry| matches!(&entry.work,
                Work::Operation { operation, address: RequestAddress::Host } if operation == "create_space"))
            {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert!(!f.lifecycle.stop_if_idle());
        fs::rename(&f.replacement, &moved).unwrap();
        scaffold::scaffold(&f.replacement, "Different", "", "", scaffold::Storage::Own).unwrap();
        drop(reader);
    };
    let (denied, ()) = tokio::join!(
        external_tool(
            &client,
            "create_space",
            json!({"name":"Wrong","folder":"wrong"})
        ),
        replace,
    );
    assert!(
        matches!(&denied, Ok(value) if value["isError"] == true),
        "{denied:?}"
    );
    assert!(!f.replacement.join("wrong").exists());
    assert!(!moved.join("wrong").exists());
    f.placement
        .projects()
        .sessions()
        .close(&f.replacement)
        .await;
    assert!(!f.placement.projects().owns_project(&f.replacement));
    assert!(f.lifecycle.stop_if_idle());
    let stopped = external_tool(
        &client,
        "create_space",
        json!({"name":"Late","folder":"late"}),
    )
    .await;
    assert!(stopped.is_err(), "{stopped:?}");
    assert!(!f.replacement.join("late").exists());
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn prepared_tool_host_uses_actual_short_read_and_mutation_owner() {
    let f = RecoveryClaimFixture::new().await;
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_ne!(
        report.state,
        svode_runtime::project_runtime::StartupRecoveryState::Unknown
    );

    let root = &f.replacement;
    init_tool_repository(root);
    let config = root.join(".svode/config.json");
    let mut config_value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    config_value["assets"] = json!({"strategy":"in-git"});
    fs::write(config, serde_json::to_vec(&config_value).unwrap()).unwrap();

    fs::write(
        root.join("needle.md"),
        "---\ntitle: Needle\n---\nExisting note body\n",
    )
    .unwrap();
    let request = admitted_tool_request(&f, root, None).await;
    let work = f.placement.git_service().local_turn_work();
    let call = |name, args| {
        f.placement
            .call_admitted_local_tool(&request, None, work.as_ref(), name, args)
    };
    let read = call("read_page", json!({"path":"needle.md"})).await;
    assert!(!read.is_error, "{read:?}");
    assert_eq!(
        read.structured_content.unwrap()["page"]["body"],
        "Existing note body\n"
    );
    // Ordinary filesystem read did not open any index or store.
    assert!(!root.join(".svode/index.db").exists());
    assert!(!database_path(root).exists());
    let search = call("search_pages", json!({"query":"Needle"})).await;
    assert!(!search.is_error, "{search:?}");
    assert!(
        !search.structured_content.unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(root.join(".svode/index.db").exists());
    assert!(!database_path(root).exists());
    assert!(!f.placement.serves(root));
    assert!(f.placement.projects().routines().is_protected());
    assert_eq!(f.lifecycle.status().work.len(), 1);
    let write = call(
        "create_page",
        json!({"title":"Created","parentPath":"","content":"Immediate short publication"}),
    )
    .await;
    assert!(!write.is_error, "{write:?}");
    assert!(database_path(root).exists());
    let created = write.structured_content.unwrap();
    let path = created["path"]
        .as_str()
        .or_else(|| created["page"]["path"].as_str())
        .unwrap();
    assert!(root.join(path).is_file());
    assert_eq!(
        created["warnings"].as_array().map(Vec::len).unwrap_or(0),
        0,
        "{created:?}"
    );
    let found = call("search_pages", json!({"query":"Created"})).await;
    assert!(!found.is_error, "{found:?}");
    assert!(
        !found.structured_content.unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let current = call("read_page", json!({"path":path})).await;
    assert!(!current.is_error, "{current:?}");
    let source_version = current.structured_content.unwrap()["sourceVersion"].clone();
    let edited = call("write_page", json!({
        "path":path, "content":"Changed through prepared short owner", "sourceVersion":source_version
    })).await;
    assert!(!edited.is_error, "{edited:?}");
    assert!(
        fs::read_to_string(root.join(path))
            .unwrap()
            .contains("Changed through prepared short owner")
    );
    let runtime = f
        .placement
        .projects()
        .bind_admitted_local_mcp_cache(&f.lifecycle, &request)
        .await
        .unwrap();
    let pool = runtime
        .index
        .existing_pool(&IndexKey::Root(root.clone()))
        .await
        .unwrap();
    let indexed: String = sqlx::query_scalar("SELECT body_preview FROM pages WHERE file_path = ?")
        .bind(path)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        indexed.contains("Changed through prepared short owner"),
        "{indexed}"
    );
    drop(pool);
    let owner = call(
        "create_page",
        json!({"title":"Attach owner","parentPath":""}),
    )
    .await;
    assert!(!owner.is_error, "{owner:?}");
    let owner_path = owner.structured_content.unwrap()["path"]
        .as_str()
        .unwrap()
        .to_string();
    let asset = f._fixture.path().join("short.png");
    fs::write(&asset, b"image").unwrap();
    let imported = call(
        "import_asset",
        json!({"contentPath":owner_path,"sourcePath":asset}),
    )
    .await;
    assert!(!imported.is_error, "{imported:?}");
    let imported = imported.structured_content.unwrap();
    let content = imported["contentPath"].as_str().unwrap();
    assert_ne!(content, owner_path);
    assert!(
        root.join(imported["attachmentPath"].as_str().unwrap())
            .is_file()
    );
    let pool = runtime
        .index
        .existing_pool(&IndexKey::Root(root.clone()))
        .await
        .unwrap();
    let renamed: i64 = sqlx::query_scalar("SELECT count(*) FROM pages WHERE file_path = ?")
        .bind(content)
        .fetch_one(&pool)
        .await
        .unwrap();
    let old: i64 = sqlx::query_scalar("SELECT count(*) FROM pages WHERE file_path = ?")
        .bind(&owner_path)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((renamed, old), (1, 0));
    let history = call("run_routine", json!({})).await;
    assert!(history.is_error);
    assert!(root.join(path).exists());
    // Physical retarget cannot be read through an admitted original
    // request, even while its short session and Work remain retained.
    let moved = root.with_extension("old");
    {
        let read_current = call("read_page", json!({"path":path})).await;
        assert!(!read_current.is_error, "{read_current:?}");
        let source_version = read_current.structured_content.unwrap()["sourceVersion"].clone();
        let original_bytes = fs::read(root.join(path)).unwrap();
        let nonces = f.placement.0.nonces.clone();
        let (locked, wait_locked) = tokio::sync::oneshot::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        let publication = tokio::task::spawn_blocking(move || {
            nonces
                .with_source_publication(|| {
                    locked.send(()).unwrap();
                    wait_release
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                    Ok(())
                })
                .unwrap()
        });
        wait_locked.await.unwrap();
        let pending_write = call(
            "write_page",
            json!({
                "path":path, "content":"Must not replace a retargeted source", "sourceVersion":source_version
            }),
        );
        tokio::pin!(pending_write);
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
            result = &mut pending_write => panic!("write escaped source-publication wait: {result:?}"),
        }
        assert_eq!(fs::read(root.join(path)).unwrap(), original_bytes);
        fs::rename(root, &moved).unwrap();
        scaffold::scaffold(root, "Retarget", "", "", scaffold::Storage::Own).unwrap();
        fs::write(
            root.join("needle.md"),
            "---
title: Needle
---
Different source
",
        )
        .unwrap();
        if path != "needle.md" {
            fs::write(root.join(path), &original_bytes).unwrap();
        }
        release.send(()).unwrap();
        publication.await.unwrap();
        let no_effect = pending_write.await;
        assert!(no_effect.is_error, "{no_effect:?}");
        assert_eq!(fs::read(root.join(path)).unwrap(), original_bytes);
        assert_eq!(fs::read(moved.join(path)).unwrap(), original_bytes);
    }
    let refused = call("read_page", json!({"path":"needle.md"})).await;
    assert!(refused.is_error);
    assert_eq!(
        refused.structured_content.unwrap()["error"]["code"],
        "RUNTIME_UNAVAILABLE"
    );
    let denied = call("create_page", json!({"title":"Forbidden","parentPath":""})).await;
    assert!(denied.is_error);
    assert!(!root.join("Forbidden.md").exists());
    assert!(!root.join("forbidden.md").exists());
    fs::remove_dir_all(root).unwrap();
    fs::rename(moved, root).unwrap();
    drop(request);
    f.placement.projects().sessions().close(root).await;
    assert!(f.lifecycle.status().work.is_empty());
    assert!(f.listener.owner().project_owner(root).unwrap().is_none());
}

#[tokio::test]
async fn prepared_tool_host_uses_served_owner_for_tools_and_app_status() {
    let f = RecoveryClaimFixture::new().await;
    init_tool_repository(&f.project);
    let child = local_active_context::clean_open_project(&f).await;
    let app = child.join("demo");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("app.yaml"), "runtime:\n  type: process\n  start:\n    argv: [echo, fixture]\n  url: http://127.0.0.1:1\n").unwrap();
    let request = admitted_tool_request(&f, &f.project, Some(&child)).await;
    assert!(request.uses_served_index());
    let work = f.placement.git_service().local_turn_work();
    let call = |name, args| {
        f.placement
            .call_admitted_local_tool(&request, None, work.as_ref(), name, args)
    };
    let create = call(
        "create_page",
        json!({"title":"Tool Leaf","parentPath":"","spaceId":"root","content":"Tool note"}),
    )
    .await;
    assert!(!create.is_error, "{create:?}");
    let result = create.structured_content.unwrap();
    let path = result["path"]
        .as_str()
        .or_else(|| result["page"]["path"].as_str())
        .unwrap_or("tool-leaf.md");
    assert!(f.project.join(path).exists(), "{result:?}");
    assert!(!child.join(path).exists());
    let read = call("read_page", json!({"path":path,"spaceId":"root"})).await;
    assert!(!read.is_error, "{read:?}");
    assert_eq!(
        read.structured_content.unwrap()["page"]["body"]
            .as_str()
            .unwrap()
            .trim(),
        "Tool note"
    );
    let status = call(
        "get_app_status",
        json!({"ownerPath":"demo","spaceId":"child"}),
    )
    .await;
    assert!(!status.is_error, "{status:?}");
    assert!(!f.placement.projects().apps().retained_app(&f.project, &app));
    let stop = call(
        "control_app",
        json!({"ownerPath":"demo","spaceId":"child","action":"stop"}),
    )
    .await;
    assert!(!stop.is_error, "{stop:?}");
    assert!(!f.placement.projects().apps().retained_app(&f.project, &app));
    // Other native placement cannot use this request even with the
    // current host's version authority; no second writer is created.
    let other = RecoveryClaimFixture::new().await;
    let denied = other
        .placement
        .call_admitted_local_tool(
            &request,
            None,
            work.as_ref(),
            "read_page",
            json!({"path":path}),
        )
        .await;
    assert!(denied.is_error);
    assert_eq!(
        denied.structured_content.unwrap()["error"]["code"],
        "RUNTIME_UNAVAILABLE"
    );
    drop(request);
    f.placement.projects().sessions().close(&f.project).await;
}

#[tokio::test]
async fn prepared_tool_host_short_mutation_projects_publish_index_and_routine_events() {
    use sqlx::{
        Connection,
        sqlite::{SqliteConnectOptions, SqliteConnection},
    };
    use svode_core::routines::model::ResolvedRoutineOwner;
    use svode_core::routines::{authority, store_state::RoutineStoreState};

    // The same existing protected short owner handles a physical target
    // both outside Home and registered but unopened. No served index,
    // registration change, scheduler, or extra operational writer.
    for registered in [false, true] {
        let f = RecoveryClaimFixture::new().await;
        let root = if registered {
            &f.project
        } else {
            &f.replacement
        };
        init_tool_repository(root);
        let child = registered.then(|| {
            let child = root.join("child");
            scaffold::scaffold(&child, "Child", "", "", scaffold::Storage::Own).unwrap();
            let config = root.join(".svode/config.json");
            let mut value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
            value["spaces"] = json!([{"id":"child","path":"child"}]);
            fs::write(config, serde_json::to_vec(&value).unwrap()).unwrap();
            child
        });
        if registered {
            let previous = RoutineStoreState::new();
            previous
                .get_or_create(&IndexKey::Root(root.clone()), root)
                .await
                .unwrap();
            previous
                .get_or_create(
                    &IndexKey::Space {
                        project: root.clone(),
                        space_id: "child".into(),
                    },
                    child.as_ref().unwrap(),
                )
                .await
                .unwrap();
            previous.close_all().await;
        }
        let report = f.placement.recover_prepared_startup().await.unwrap();
        assert_ne!(
            report.state,
            svode_runtime::project_runtime::StartupRecoveryState::Unknown
        );

        let registry_bytes = fs::read(registry::file(&f.config)).unwrap();
        let request = admitted_tool_request(&f, root, child.as_deref()).await;
        assert!(!request.uses_served_index());
        let work = f.placement.git_service().local_turn_work();
        let call = |name, args| {
            f.placement
                .call_admitted_local_tool(&request, None, work.as_ref(), name, args)
        };
        let collection = call(
            "create_collection",
            json!({
                "title":"Tasks", "spaceId":"root", "parentPath":"", "columns":[{"name":"reviewed","type":"text"}]
            }),
        )
        .await;
        assert!(!collection.is_error, "{collection:?}");
        let collection = collection.structured_content.unwrap();
        let path = collection["collectionPath"].as_str().unwrap();
        assert_eq!(collection["warnings"], json!([]), "{collection:?}");

        let definition = json!({
            "name":"Observe entry", "enabled":true,
            "trigger":{"type":"event","event":"collection.entry_created"},
            "action":{"type":"update_properties","target":"trigger.entry","set":{"reviewed":"yes"}},
            "body":"Record entry."
        });
        let create = call(
            "create_routine",
            json!({
                "spaceId":"root", "collectionPath":path, "definition":definition,
                "confirmAutomaticExecution":true
            }),
        )
        .await;
        assert!(!create.is_error, "{create:?}");
        let created = create.structured_content.unwrap();
        let id = created["routineId"].as_str().unwrap().to_string();
        assert!(created["detail"]["valid"].as_bool().unwrap(), "{created:?}");
        let read = call(
            "get_routine",
            json!({
                "spaceId":"root", "collectionPath":path, "routineId":id
            }),
        )
        .await;
        assert!(!read.is_error, "{read:?}");
        let read = read.structured_content.unwrap();
        assert_eq!(read["fingerprint"], created["fingerprint"]);
        assert!(!read["diagnostics"].as_array().is_some_and(|values| {
            values
                .iter()
                .any(|v| v["code"] == "routine_cache_unavailable")
        }));

        // This test's exact local collection consent is separate from
        // definition confirmation. It is not granted by any tool.
        authority::set_key(
            root,
            &ResolvedRoutineOwner::indexed_collection_identity(&IndexKey::Root(root.clone()), path),
            true,
        )
        .unwrap();
        let item = call(
            "create_page",
            json!({
                "title":"First entry", "spaceId":"root", "parentPath":path, "content":"Short event",
            }),
        )
        .await;
        assert!(!item.is_error, "{item:?}");
        let item = item.structured_content.unwrap();
        let item_path = item["path"]
            .as_str()
            .or_else(|| item["page"]["path"].as_str())
            .unwrap();
        assert!(root.join(item_path).is_file());
        let runtime = f
            .placement
            .projects()
            .bind_admitted_local_mcp_cache(&f.lifecycle, &request)
            .await
            .unwrap();
        let index = runtime
            .index
            .existing_pool(&IndexKey::Root(root.clone()))
            .await
            .unwrap();
        let indexed: i64 = sqlx::query_scalar("SELECT count(*) FROM pages WHERE file_path = ?")
            .bind(item_path)
            .fetch_one(&index)
            .await
            .unwrap();
        assert_eq!(
            indexed, 1,
            "targeted publication must finish before the next read"
        );
        drop(index);

        let search = call(
            "search_pages",
            json!({"query":"First entry","spaceId":"root"}),
        )
        .await;
        assert!(!search.is_error, "{search:?}");
        assert!(
            !search.structured_content.unwrap()["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        // Read-only test observation of the actual already opened database,
        // not another store owner or a repair capable connection.
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(database_path(root))
                .read_only(true),
        )
        .await
        .unwrap();
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM routine_definitions WHERE owner_path = ? AND routine_id = ?",
        )
        .bind(path)
        .bind(&id)
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!(rows, 1);
        let baseline: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM routine_observation_baseline WHERE entry_path = ?",
        )
        .bind(item_path)
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!(baseline, 1);
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM routine_event_queue WHERE routine_id = ? AND entry_path = ? AND state = 'pending'")
            .bind(&id).bind(item_path).fetch_one(&mut db).await.unwrap();
        assert_eq!(events, 1);
        let updated = call("update_routine", json!({
            "spaceId":"root", "collectionPath":path, "routineId":id,
            "expectedFingerprint":created["fingerprint"],
            "definition":{"name":"Observe updated entry", "enabled":false,
                "trigger":{"type":"event","event":"collection.entry_created"},
                "action":{"type":"update_properties","target":"trigger.entry","set":{"reviewed":"yes"}},
                "body":"Updated."
            }
        })).await;
        assert!(!updated.is_error, "{updated:?}");
        let updated = updated.structured_content.unwrap();
        let deleted = call(
            "delete_routine",
            json!({
                "spaceId":"root", "collectionPath":path, "routineId":id,
                "expectedFingerprint":updated["fingerprint"]
            }),
        )
        .await;
        assert!(!deleted.is_error, "{deleted:?}");
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM routine_definitions WHERE owner_path = ? AND routine_id = ?",
        )
        .bind(path)
        .bind(&id)
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!(rows, 0);
        db.close().await.unwrap();
        let root_key = IndexKey::Root(root.clone());
        let mut expected = vec![root_key];
        if let Some(child) = child.as_ref() {
            let child_key = IndexKey::Space {
                project: root.clone(),
                space_id: "child".into(),
            };
            let child_created = call("create_page", json!({
                "spaceId":"child", "title":"Child entry", "parentPath":"", "content":"Child body"
            })).await;
            assert!(!child_created.is_error, "{child_created:?}");
            let child_created = child_created.structured_content.unwrap();
            let child_path = child_created["path"].as_str().unwrap();
            assert!(child.join(child_path).is_file());
            assert!(!root.join(child_path).exists());
            let child_pool = runtime.index.existing_pool(&child_key).await.unwrap();
            let indexed: i64 = sqlx::query_scalar("SELECT count(*) FROM pages WHERE file_path = ?")
                .bind(child_path)
                .fetch_one(&child_pool)
                .await
                .unwrap();
            assert_eq!(indexed, 1);
            expected.push(child_key);
        }
        let actual = f
            .placement
            .projects()
            .routines()
            .open_keys_for_project(root)
            .await;
        assert_eq!(actual.len(), expected.len());
        assert!(expected.iter().all(|key| actual.contains(key)));
        assert!(!f.placement.serves(root));
        assert!(
            f.placement
                .projects()
                .index()
                .project_roots()
                .await
                .is_empty()
        );
        assert_eq!(f.lifecycle.status().work.len(), 1);
        assert_eq!(fs::read(registry::file(&f.config)).unwrap(), registry_bytes);
        drop(request);
        f.placement.projects().sessions().close(root).await;
        assert!(f.lifecycle.status().work.is_empty());
    }
}

// The real native Interface and existing provisioning/Space operation
// table drive these changes on the anchored protected placement. No
// alternate test topology writer or fixture-only initial store is used.
async fn protected_topology_client(
    f: &RecoveryClaimFixture,
) -> (ChannelClient, tokio::task::JoinHandle<()>) {
    let io = local::connect(&f.config).await.unwrap();
    let (accepted_io, caller) = f.listener.accept().await.unwrap();
    let placement = f.placement.clone();
    let lifecycle = f.lifecycle.clone();
    let access = f.access.clone();
    let host = f.host.clone();
    let server = tokio::spawn(async move {
        serve_channel_with_registry(
            accepted_io,
            &host,
            &caller,
            |subscriber, owner_device| {
                assert!(owner_device.is_none());
                ClientPlacement::registry(
                    placement.clone(),
                    subscriber,
                    lifecycle,
                    Some(access.clone()),
                    Some(access),
                    CallerAuthority::Local,
                    caller.identity().device_id.to_string(),
                    caller.identity(),
                )
                .with_project_catalogue(host.clone())
                .with_local_automation(host.clone())
            },
            "protected-topology-fixture",
            |_, _, entry| placement.serves(Path::new(&entry.path)),
            ChannelResources {
                signals: Some(placement.signals()),
                streams: Some(&placement),
                allow_owner_devices: false,
            },
        )
        .await
        .unwrap();
    });
    let client = ChannelClient::connect(io, hello()).await.unwrap();
    (client, server)
}

#[tokio::test]
async fn actual_protected_unavailable_catalogue_and_explicit_recheck_share_one_owner() {
    use svode_core::routines::store_state::RoutineStoreState;
    use svode_protocol::routing::names::{
        LIST_OPERATION, LOCAL_RECHECK_OPERATION, LOCAL_SELECT_OPERATION, SNAPSHOT_OPERATION,
    };
    let f = RecoveryClaimFixture::new().await;
    registry::add(&f.config, "disk", f.replacement.to_str().unwrap()).unwrap();
    let previous = RoutineStoreState::new();
    for root in [&f.project, &f.replacement] {
        previous
            .get_or_create(&IndexKey::Root(root.clone()), root)
            .await
            .unwrap();
    }
    previous.close_all().await;
    let parked = f.project.with_file_name("offline");
    let registry_before = fs::read(registry::file(&f.config)).unwrap();
    let store = fs::read(database_path(&f.replacement)).unwrap();
    fs::rename(&f.replacement, &parked).unwrap();
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_ne!(
        report.state,
        svode_runtime::project_runtime::StartupRecoveryState::Unknown
    );

    let (client, server) = protected_topology_client(&f).await;
    let host = async |name: &str, params: Value| {
        client
            .call(RequestAddress::Host, name, object(params))
            .await
    };
    let clean = f.host.local_project_address("unopened".into());
    let disk = f.host.local_project_address("disk".into());
    let open = async |address: &svode_protocol::ProjectAddress, path: &Path| {
        client
            .call_keyed(
                RequestAddress::Host,
                LOCAL_SELECT_OPERATION,
                object(json!({
                    "address":address, "expectedPath":path, "recordOpen":true
                })),
                client.operation_key(),
            )
            .await
    };
    let list = host(LIST_LOCAL_PROJECTS_OPERATION, json!({}))
        .await
        .unwrap();
    assert_eq!(list[0]["status"], "ready");
    assert_eq!(list[0]["projectRestriction"], "topologyLocked");
    assert_eq!(list[1]["status"], "missing");
    assert_eq!(list[1]["projectRestriction"], "missingFolder");
    assert_eq!(
        host(LIST_OPERATION, json!({}))
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        host(SNAPSHOT_OPERATION, json!({"address":disk}))
            .await
            .unwrap(),
        list[1]
    );
    assert!(open(&disk, &f.replacement).await.is_err());
    assert!(!f.replacement.exists());
    assert_eq!(open(&clean, &f.alias).await.unwrap()["outcome"], "opened");
    host(
        svode_protocol::routing::names::SET_LOCAL_AUTOMATION_HOLD,
        json!({"enabled":true}),
    )
    .await
    .unwrap();
    let address = RequestAddress::Project {
        project: clean.clone(),
    };
    let params = object(json!({"item": {"key":{"kind":"space"},"title":"Verified"}}));
    client
        .call(address.clone(), "navigation_pin", params.clone())
        .await
        .unwrap();
    let before = client
        .call(address.clone(), "navigation_read", Map::new())
        .await
        .unwrap();
    assert_eq!(before["pinned"].as_array().unwrap().len(), 1);
    assert!(
        host(
            "delete_project",
            json!({"id":"unopened","hostAddress":clean,"deleteFiles":false})
        )
        .await
        .is_err()
    );
    assert!(!f.lifecycle.stop_if_idle());
    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    fs::rename(&parked, &f.replacement).unwrap();
    // A returned disk needs an explicit verification. Independent projects
    // keep their exact claims and the list cannot update topology itself.
    let partial = host(LIST_LOCAL_PROJECTS_OPERATION, json!({}))
        .await
        .unwrap();
    assert_eq!(partial[0]["status"], "ready");
    assert_eq!(partial[0]["projectRestriction"], "topologyLocked");
    assert_eq!(partial[1]["projectRestriction"], "unverified");
    client
        .call(address.clone(), "navigation_pin", params)
        .await
        .unwrap();
    client
        .call(address.clone(), "list_spaces", Map::new())
        .await
        .unwrap();
    assert!(open(&disk, &f.replacement).await.is_err());
    f.placement.tick_current_automation(&f.access).await;
    assert!(!f.placement.serves(&f.replacement));
    assert!(!f.replacement.join(".svode/index.db").exists());
    for _ in 0..2 {
        host(LOCAL_RECHECK_OPERATION, json!({})).await.unwrap();
        let list = host(LIST_LOCAL_PROJECTS_OPERATION, json!({}))
            .await
            .unwrap();
        assert!(
            list.as_array()
                .unwrap()
                .iter()
                .all(|row| row["status"] == "ready" && row.get("projectRestriction").is_none())
        );
        assert_eq!(
            client
                .call(address.clone(), "navigation_read", Map::new())
                .await
                .unwrap(),
            before
        );
    }
    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    assert_eq!(fs::read(database_path(&f.replacement)).unwrap(), store);
    assert!(!f.placement.serves(&f.replacement));
    assert!(!f.replacement.join(".svode/index.db").exists());
    // Losing the former Routine witness has no effect on a live catalogue.
    assert!(f.placement.serves(&f.project));
    for retry in [false, true] {
        if retry {
            host(LOCAL_RECHECK_OPERATION, json!({})).await.unwrap();
        }
        let rows = host(LIST_LOCAL_PROJECTS_OPERATION, json!({}))
            .await
            .unwrap();
        assert!(
            rows.as_array()
                .unwrap()
                .iter()
                .all(|row| row["status"] == "ready")
        );
        assert_eq!(
            client
                .call(address.clone(), "navigation_read", Map::new())
                .await
                .unwrap(),
            before
        );
    }
    assert_eq!(open(&clean, &f.alias).await.unwrap()["outcome"], "opened");
    host("local_set_last_view", json!({"view":{"kind":"home"}}))
        .await
        .unwrap();
    // A registry that cannot be trusted gives neither details nor
    // addresses. In particular it cannot look like an empty copy list.
    registry::mutate(&f.config, |registry| {
        registry.spaces.push(registry.spaces[0].clone())
    })
    .unwrap();
    for operation in [
        LIST_LOCAL_PROJECTS_OPERATION,
        LIST_OPERATION,
        LOCAL_RECHECK_OPERATION,
    ] {
        assert!(host(operation, json!({})).await.is_err());
    }
    assert!(
        host(SNAPSHOT_OPERATION, json!({"address":disk}))
            .await
            .is_err()
    );
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn catalogue_keeps_disjoint_projects_open_across_corrupt_history_and_folder_replacement() {
    use svode_protocol::routing::names::{LOCAL_RECHECK_OPERATION, LOCAL_SELECT_OPERATION};
    let f = RecoveryClaimFixture::new().await;
    let third = f.project.with_file_name("third");
    scaffold::scaffold(&third, "Third", "", "", scaffold::Storage::Own).unwrap();
    registry::add(&f.config, "second", f.replacement.to_str().unwrap()).unwrap();
    registry::add(&f.config, "third", third.to_str().unwrap()).unwrap();
    let history = database_path(&f.project);
    fs::write(&history, b"damaged history").unwrap();
    fs::write(f.replacement.join("neighbor.md"), "Neighbor body").unwrap();
    let anchor = f.config.join("routine-discovery-integrity-v1");
    fs::write(&anchor, b"damaged anchor").unwrap();
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_eq!(
        report.state,
        svode_runtime::project_runtime::StartupRecoveryState::Clean
    );
    let (client, server) = protected_topology_client(&f).await;
    let list = async |client: &ChannelClient| {
        client
            .call(
                RequestAddress::Host,
                LIST_LOCAL_PROJECTS_OPERATION,
                Map::new(),
            )
            .await
            .unwrap()
    };
    let open = async |client: &ChannelClient, id: &str, path: &Path| {
        client.call_keyed(
        RequestAddress::Host, LOCAL_SELECT_OPERATION,
        object(json!({"address":f.host.local_project_address(id.into()), "expectedPath":path, "recordOpen":false})),
        client.operation_key(),
    ).await
    };
    let rows = list(&client).await;
    assert_eq!(rows.as_array().unwrap().len(), 3);
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .all(|row| row["status"] == "ready")
    );
    assert_eq!(
        open(&client, "unopened", &f.alias).await.unwrap()["outcome"],
        "opened"
    );
    let parked = f.project.with_file_name("parked");
    fs::rename(&third, &parked).unwrap();
    scaffold::scaffold(&third, "Substitute", "", "", scaffold::Storage::Own).unwrap();
    for retry in [false, true] {
        if retry {
            client
                .call(RequestAddress::Host, LOCAL_RECHECK_OPERATION, Map::new())
                .await
                .unwrap();
        }
        let rows = list(&client).await;
        assert_eq!(rows[0]["status"], "ready");
        assert_eq!(rows[1]["status"], "ready");
        assert_eq!(rows[2]["projectRestriction"], "unverified");
        assert!(open(&client, "third", &third).await.is_err());
        assert_eq!(
            open(&client, "second", &f.replacement).await.unwrap()["outcome"],
            "opened"
        );
    }
    fs::rename(&third, f.project.with_file_name("substitute")).unwrap();
    fs::rename(&parked, &third).unwrap();
    client
        .call(RequestAddress::Host, LOCAL_RECHECK_OPERATION, Map::new())
        .await
        .unwrap();
    assert!(
        list(&client)
            .await
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["status"] == "ready")
    );
    client.close().await.unwrap();
    server.await.unwrap();

    let (rejoined, server) = protected_topology_client(&f).await;
    let rows = list(&rejoined).await;
    assert_eq!(rows[1]["status"], "ready");
    assert_eq!(
        open(&rejoined, "second", &f.replacement).await.unwrap()["outcome"],
        "opened"
    );
    let neighbor = f.host.local_project_address("second".into());
    let page = rejoined
        .call(
            RequestAddress::Space {
                project: neighbor,
                space_id: None,
            },
            "read_page",
            object(json!({"path":"neighbor.md"})),
        )
        .await
        .unwrap();
    assert_eq!(page["body"], "Neighbor body");
    assert_eq!(fs::read(history).unwrap(), b"damaged history");
    assert_eq!(fs::read(anchor).unwrap(), b"damaged anchor");
    rejoined.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn actual_protected_unavailable_rejects_degraded_selection_until_full_recheck() {
    use svode_protocol::routing::names::{LOCAL_RECHECK_OPERATION, LOCAL_SELECT_OPERATION};
    let f = RecoveryClaimFixture::new().await;
    registry::add(&f.config, "disk", f.replacement.to_str().unwrap()).unwrap();
    let parked = f.project.with_file_name("offline");
    let config_file = f.project.join(".svode/config.json");
    fs::write(&config_file, b"{").unwrap();
    let registry_before = fs::read(registry::file(&f.config)).unwrap();
    f.placement.recover_prepared_startup().await.unwrap();
    let (client, server) = protected_topology_client(&f).await;
    let address = f.host.local_project_address("unopened".into());
    let select = async || {
        client
            .call_keyed(
                RequestAddress::Host,
                LOCAL_SELECT_OPERATION,
                object(json!({
                    "address":address, "expectedPath":f.alias, "recordOpen":false
                })),
                client.operation_key(),
            )
            .await
    };
    assert_eq!(select().await.unwrap()["outcome"], "config_unreadable");
    fs::rename(&f.replacement, &parked).unwrap();
    client
        .call(RequestAddress::Host, LOCAL_RECHECK_OPERATION, Map::new())
        .await
        .unwrap();
    assert!(select().await.is_err());
    let list = client
        .call(
            RequestAddress::Host,
            LIST_LOCAL_PROJECTS_OPERATION,
            Map::new(),
        )
        .await
        .unwrap();
    assert_eq!(list[0]["projectRestriction"], "unverified");
    assert_eq!(list[1]["projectRestriction"], "missingFolder");
    fs::rename(&parked, &f.replacement).unwrap();
    assert!(select().await.is_err());
    client
        .call(RequestAddress::Host, LOCAL_RECHECK_OPERATION, Map::new())
        .await
        .unwrap();
    assert_eq!(select().await.unwrap()["outcome"], "config_unreadable");
    assert_eq!(fs::read(config_file).unwrap(), b"{");
    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    assert!(!database_path(&f.project).exists());
    assert!(!database_path(&f.replacement).exists());
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn actual_protected_host_operations_require_live_registry_and_complete_startup() {
    // Exercise the real Git owner in a process with no inherited Git or
    // client configuration. Never change the test runner's environment.
    const CHILD: &str = "SVODE_PROTECTED_HOST_FIXTURE_HOME";
    let Some(home) = std::env::var_os(CHILD) else {
        let home = tempfile::tempdir().unwrap();
        let name = format!(
            "{}::actual_protected_host_operations_require_live_registry_and_complete_startup",
            module_path!().split_once("::").unwrap().1
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env(CHILD, home.path())
            .env("HOME", home.path())
            .env("CFFIXED_USER_HOME", home.path())
            .env("SHELL", "/bin/sh")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", home.path().join(".gitconfig"))
            .current_dir(home.path())
            .output()
            .unwrap();
        assert!(
            output.status.success() && home.path().join(".gitconfig").is_file(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    let git_config = Path::new(&home).join(".gitconfig");
    assert_eq!(std::env::var_os("HOME").unwrap(), home);
    assert_eq!(
        PathBuf::from(std::env::var_os("GIT_CONFIG_GLOBAL").unwrap()),
        git_config
    );
    assert!(!git_config.exists());
    let f = RecoveryClaimFixture::new().await;
    registry::remove(&f.config, "unopened").unwrap();
    let (client, server) = protected_topology_client(&f).await;
    assert_eq!(client.hello().instance_id, f.host.identity().instance_id);
    let host = async |name: &str, params: Value| {
        client
            .call(RequestAddress::Host, name, object(params))
            .await
    };
    let first = host("get_git_identity", json!({})).await.unwrap();
    assert!(first["global"].is_null());
    let params = json!({
        "name":"Fixture", "email":"fixture@example.invalid",
        "expectedFingerprint":first["fingerprint"]
    });
    fenced(host("set_git_identity", params.clone()).await);
    assert!(!git_config.exists());
    assert_eq!(
        f.placement.recover_prepared_startup().await.unwrap().state,
        svode_runtime::project_runtime::StartupRecoveryState::Clean
    );
    let saved = host("set_git_identity", params.clone()).await.unwrap();
    assert_eq!(saved["status"], "updated");
    assert_eq!(saved["canonical"]["global"]["name"], "Fixture");
    assert_eq!(
        host("get_git_identity", json!({})).await.unwrap(),
        saved["canonical"]
    );
    let saved_bytes = fs::read(&git_config).unwrap();
    assert!(String::from_utf8_lossy(&saved_bytes).contains("fixture@example.invalid"));

    // Handwritten, dual-scope and keyed Interface bindings share the
    // same Work gate. A repeated key still returns the original creation.
    host("local_set_last_view", json!({"view":{"kind":"home"}}))
        .await
        .unwrap();
    assert_eq!(
        host("local_last_view", json!({})).await.unwrap()["lastView"]["kind"],
        "home"
    );
    let recovery = host(
        "recover_app_variables",
        json!({"source":{"scope":"global"}}),
    )
    .await
    .unwrap();
    assert_eq!(recovery["completed"], false);
    let key = client.operation_key();
    let create =
        object(json!({"definition":{"name":"Fixture","command":"fixture-absent"},"checked":false}));
    let agent = client
        .call_keyed(
            RequestAddress::Host,
            "agent_custom_add",
            create.clone(),
            key,
        )
        .await
        .unwrap();
    assert_eq!(agent["name"], "Fixture");
    assert_eq!(
        client
            .call_keyed(RequestAddress::Host, "agent_custom_add", create, key)
            .await
            .unwrap(),
        agent
    );
    check_protected_sign_in(&f, &client, Path::new(&home)).await;
    check_protected_owner_device(&f, params).await;

    // The string alone is not a request. No raw Host Work, foreign
    // addressed calls or injected project path can use this admission.
    for operation in [
        "opaque",
        "local_mcp_request",
        "create_space",
        "set_git_identity",
        OPEN_OPERATION,
    ] {
        assert!(matches!(f.lifecycle.admit(Work::Operation {
            operation: operation.into(),
            address: RequestAddress::Host,
        }), Err(RuntimeError::Operation { ref code, .. }) if code == "project_startup_unverified"));
    }
    assert!(matches!(
        host("opaque", json!({})).await,
        Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
    ));
    assert!(matches!(
        host("git_credential_save_clone", json!({})).await,
        Err(ChannelError::Operation(
            RuntimeError::InvalidParameters { .. }
        ))
    ));
    assert!(matches!(
        host("mcp_get_status", json!({"projectPath":f.project})).await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    let unserved = RequestAddress::Project {
        project: f.host.local_project_address("unopened".into()),
    };
    assert!(matches!(
        client
            .call(
                unserved,
                "recover_app_variables",
                object(json!({"source":{"scope":"project"}}))
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    assert!(f.lifecycle.status().work.is_empty());

    // Host mutations depend on the verified owner and registry alone.
    host("local_set_last_view", json!({"view":{"kind":"home"}}))
        .await
        .unwrap();
    host("mcp_get_status", json!({})).await.unwrap();
    assert_eq!(fs::read(git_config).unwrap(), saved_bytes);
    client.close().await.unwrap();
    server.await.unwrap();
}

async fn check_protected_owner_device(f: &RecoveryClaimFixture, params: Value) {
    use svode_core::runtime::identity::{DeviceIdentity, ParticipantProfile, ProfileMutation};
    let (io, server) = local_active_context::accepted_interface(f).await;
    let owner = ChannelClient::connect_owner(
        io,
        svode_protocol::ClientHello {
            client_class: svode_protocol::ClientClass::Desktop,
            ..hello()
        },
        DeviceIdentity {
            id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
            name: "Remote owner device".into(),
        },
        Some(f.host.identity().machine.id),
    )
    .await
    .unwrap();
    let profile = ParticipantProfile {
        name: "Remote".into(),
        email: "remote@example.invalid".into(),
    };
    assert_eq!(
        owner.confirm_owner_profile(&profile).await.unwrap(),
        profile
    );
    let revision = owner.read_owner_profile().await.unwrap().revision;
    let updated = ParticipantProfile {
        name: "Updated".into(),
        ..profile
    };
    assert!(matches!(
        owner.update_owner_profile(revision, &updated).await.unwrap(),
        ProfileMutation::Saved { canonical } if canonical.profile == Some(updated)
    ));
    for (name, args) in [
        ("set_git_identity", params),
        ("mcp_get_status", json!({})),
        ("local_agent_sign_in_start", json!({"agent":"codex"})),
    ] {
        assert!(
            matches!(
                owner.call(RequestAddress::Host, name, object(args)).await,
                Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
            ),
            "{name}"
        );
    }
    owner.close().await.unwrap();
    server.await.unwrap();
}

async fn check_protected_sign_in(f: &RecoveryClaimFixture, client: &ChannelClient, home: &Path) {
    use svode_core::agent_adapters::AgentAdapterKind;
    use svode_protocol::routing::names::local_sign_in::{CLOSE, START};
    use svode_runtime::terminal::local_sign_in;

    // The short request returns, but a separate Work must hold the real
    // PTY until the synthetic provider exits or is explicitly closed.
    let program = home.join("fixture-login");
    svode_testkit::write_executable(
        &program,
        "#!/bin/sh\n[ \"$1\" = login ] || exit 1\n: > login-started\nread answer\n",
    )
    .unwrap();
    fs::create_dir_all(home.join(".svode")).unwrap();
    fs::write(
        home.join(".svode/local.json"),
        json!({"agent":{"cliPaths":{"codex":program}}}).to_string(),
    )
    .unwrap();
    let (_, executable, _) =
        local_sign_in::plan_sign_in(f.placement.setup(), AgentAdapterKind::Codex)
            .await
            .unwrap();
    assert_eq!(Path::new(&executable), program);
    let session = client
        .call(
            RequestAddress::Host,
            START,
            object(json!({"agent":"codex"})),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !home.join("login-started").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let status = f.lifecycle.status();
    assert_eq!(status.work.len(), 1);
    assert_eq!(
        status.work[0].work,
        Work::Operation {
            operation: START.into(),
            address: RequestAddress::Host
        }
    );
    assert!(!f.lifecycle.stop_if_idle());
    assert!(!f.lifecycle.stop_for_update(None));
    assert!(matches!(
        local::control::request_stop(client, None).await.unwrap(),
        svode_runtime::lifecycle::StopOutcome::NeedsConfirmation { status: current } if current == status
    ));
    client
        .call(
            RequestAddress::Host,
            CLOSE,
            object(json!({"ptyId":session["ptyId"]})),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !f.lifecycle.status().work.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn actual_protected_topology_native_project_space_create_close_remove() {
    use svode_protocol::RequestAddress;
    let f = RecoveryClaimFixture::new().await;
    registry::remove(&f.config, "unopened").unwrap();
    assert_eq!(
        f.placement.recover_prepared_startup().await.unwrap().state,
        svode_runtime::project_runtime::StartupRecoveryState::Clean
    );
    let (client, server) = protected_topology_client(&f).await;
    let root = f.project.parent().unwrap().join("new-project");
    let project = client
        .call_keyed(
            RequestAddress::Host,
            "create_project",
            object(json!({"name":"New Project","icon":"", "path":root, "description":null})),
            client.operation_key(),
        )
        .await
        .unwrap();
    let id = project["id"].as_str().unwrap().to_owned();
    let address = f.host.local_project_address(id);
    let target = RequestAddress::Project {
        project: address.clone(),
    };
    let owner = f.listener.owner();
    assert!(database_path(&root).exists());
    assert!(svode_core::routines::authority::storage_was_created(&root).unwrap());
    assert_eq!(owner.project_owner(&root).unwrap(), Some(owner.identity()));
    assert!(!f.placement.serves(&root));
    client
        .call_keyed(
            RequestAddress::Host,
            OPEN_OPERATION,
            object(json!({"path":root})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert!(f.placement.serves(&root));
    for (key, value) in [
        ("user.name", "Fixture"),
        ("user.email", "fixture@example.invalid"),
    ] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["config", key, value])
                .status()
                .unwrap()
                .success()
        );
    }
    // A previous installation's unreadable discovery data cannot gate
    // either phase of a Space transaction, including Git preparation.
    let anchor = f.config.join("routine-discovery-integrity-v1");
    fs::write(&anchor, b"stale").unwrap();
    for kind in ["independent", "submodule"] {
        let created = client
            .call_keyed(
                target.clone(),
                "create_space",
                object(json!({"name":kind,"icon":"","folderName":kind,"gitType":kind})),
                client.operation_key(),
            )
            .await
            .unwrap();
        let spaces = svode_core::page::registered_spaces(&root).unwrap();
        assert_eq!(spaces.len(), 1);
        assert_eq!(spaces[0].id, created["id"].as_str().unwrap());
        assert_eq!(spaces[0].path, kind);
        assert!(root.join(kind).join(".git").exists());
        client
            .call(
                target.clone(),
                "delete_space",
                object(json!({"spaceId":created["id"],"deleteFiles":false})),
            )
            .await
            .unwrap();
        assert!(
            svode_core::page::registered_spaces(&root)
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(fs::read(&anchor).unwrap(), b"stale");
    // Actual inline child creation in the existing core owner produces
    // one native fresh store, then the same index reconciler consumes it.
    let child = client
        .call_keyed(
            target.clone(),
            "create_space",
            object(json!({"name":"Child","icon":"","folderName":"child","gitType":"inline"})),
            client.operation_key(),
        )
        .await
        .unwrap();
    let child_id = child["id"].as_str().unwrap();
    assert!(database_path(&root.join("child")).exists());
    assert!(svode_core::routines::authority::storage_was_created(&root.join("child")).unwrap());
    // Retarget the same logical Space only to an independently verified
    // existing physical store. Do not replace/reinitialize the old data.
    use std::os::unix::fs::MetadataExt;
    let old_inode = fs::metadata(database_path(&root.join("child")))
        .unwrap()
        .ino();
    let other = client
        .call_keyed(
            target.clone(),
            "create_space",
            object(json!({"name":"Second","icon":"","folderName":"second","gitType":"inline"})),
            client.operation_key(),
        )
        .await
        .unwrap();
    client
        .call(
            target.clone(),
            "delete_space",
            object(json!({
                "spaceId":other["id"],"deleteFiles":false
            })),
        )
        .await
        .unwrap();
    let new_inode = fs::metadata(database_path(&root.join("second")))
        .unwrap()
        .ino();
    let mut cfg = svode_core::space_config::read(&root).unwrap();
    cfg.spaces
        .as_mut()
        .unwrap()
        .iter_mut()
        .find(|space| space.id == child_id)
        .unwrap()
        .path = "second".into();
    client
        .call(
            RequestAddress::Space {
                project: address.clone(),
                space_id: None,
            },
            "save_space_config",
            object(json!({"configData":cfg})),
        )
        .await
        .unwrap();
    assert_eq!(
        fs::metadata(database_path(&root.join("child")))
            .unwrap()
            .ino(),
        old_inode
    );
    assert_eq!(
        fs::metadata(database_path(&root.join("second")))
            .unwrap()
            .ino(),
        new_inode
    );
    assert_eq!(
        svode_core::page::registered_spaces(&root).unwrap()[0].path,
        "second"
    );
    let work = f
        .lifecycle
        .admit(Work::Operation {
            operation: "fixture_readback".into(),
            address: target.clone(),
        })
        .unwrap();
    drop(work);
    client
        .call(
            target.clone(),
            "delete_space",
            object(json!({
                "spaceId":child_id, "deleteFiles":false,
            })),
        )
        .await
        .unwrap();
    assert!(database_path(&root.join("child")).exists());
    assert!(
        svode_core::page::registered_spaces(&root)
            .unwrap()
            .is_empty()
    );
    f.placement
        .projects()
        .close_project(&f.placement, &root, false)
        .await;
    assert!(!f.placement.serves(&root));
    assert_eq!(owner.project_owner(&root).unwrap(), Some(owner.identity()));
    client
        .call_keyed(
            RequestAddress::Host,
            OPEN_OPERATION,
            object(json!({"path":root})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert!(f.placement.serves(&root));
    let removing = object(json!({
        "id":address.project_id,"hostAddress":address,"deleteFiles":false
    }));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match client
                .call(RequestAddress::Host, "delete_project", removing.clone())
                .await
            {
                Ok(_) => break,
                Err(ChannelError::Operation(RuntimeError::Operation { code, evidence }))
                    if code == "project_live_work"
                        && evidence["work"].as_array().is_some_and(|work| {
                            !work.is_empty()
                                && work
                                    .iter()
                                    .all(|item| item["operation"] == "background_index")
                        }) =>
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                other => panic!("exact protected removal: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(database_path(&root).exists());
    assert!(!f.placement.serves(&root));
    assert!(owner.project_owner(&root).unwrap().is_none());
    assert!(
        registry::read_existing(&f.config)
            .unwrap()
            .spaces
            .is_empty()
    );
    assert!(f.lifecycle.status().work.is_empty());
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn actual_protected_topology_native_existing_without_history_opens_and_external_retarget_refuses()
 {
    use svode_core::index::IndexKey;
    use svode_core::routines::store_state::RoutineStoreState;
    let f = RecoveryClaimFixture::new().await;
    let previous = RoutineStoreState::new();
    previous
        .get_or_create(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    previous.close_all().await;
    assert_eq!(
        f.placement.recover_prepared_startup().await.unwrap().state,
        svode_runtime::project_runtime::StartupRecoveryState::Clean
    );
    let (client, server) = protected_topology_client(&f).await;
    assert!(!database_path(&f.replacement).exists());
    client
        .call_keyed(
            RequestAddress::Host,
            OPEN_OPERATION,
            object(json!({"path":f.replacement})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert!(f.placement.serves(&f.replacement));
    // A Host-addressed repair still needs the exact registered claim.
    let project = f.host.local_project_address("unopened".into());
    assert!(matches!(
        client
            .call(
                RequestAddress::Host,
                "local_config_repair_resolve",
                object(json!({
                    "address":project, "expectedPath":f.alias, "expectedCanonical":f.replacement,
                    "action":{"kind":"resolve","resolution":{"type":"side","side":"ours"}}
                }))
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    // Physical alias selects the original retained registration rather
    // than creating a second owner or registry entry.
    client
        .call_keyed(
            RequestAddress::Host,
            OPEN_OPERATION,
            object(json!({"path":f.alias})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert!(f.placement.serves(&f.project));
    assert_eq!(registry::read_existing(&f.config).unwrap().spaces.len(), 2);
    let old_database = fs::metadata(database_path(&f.project)).unwrap();
    let replacement = f.project.join("external-child");
    scaffold::scaffold(
        &replacement,
        "External",
        "",
        "",
        scaffold::Storage::Inherited,
    )
    .unwrap();
    let mut config = svode_core::space_config::read(&f.project).unwrap();
    config.spaces = Some(vec![svode_core::space_config::SpaceRef {
        id: "external".into(),
        path: "external-child".into(),
        repo: None,
        extensions: Default::default(),
    }]);
    svode_core::space_config::write(&f.project, &config).unwrap();
    // External topology cannot silently replace the operational source.
    assert!(
        f.placement
            .projects()
            .reconcile_spaces(&f.placement, &f.project, true)
            .await
            .is_err()
    );
    assert!(!database_path(&replacement).exists());
    let candidate = f.project.parent().unwrap().join("refused-fresh");
    // The project address fails revalidation before operation dispatch.
    // The Host write still reaches the installation startup fence.
    assert!(matches!(
        client
            .call(
                RequestAddress::Project { project },
                "recover_app_variables",
                object(json!({"source":{"scope":"project"}})),
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    fenced(
        client
            .call(
                RequestAddress::Host,
                "local_set_last_view",
                object(json!({"view":{"kind":"home"}})),
            )
            .await,
    );
    assert!(
        client
            .call_keyed(
                RequestAddress::Host,
                "create_project",
                object(json!({"name":"Refused","icon":"","path":candidate,"description":null})),
                client.operation_key()
            )
            .await
            .is_err()
    );
    assert!(!candidate.exists());
    assert_eq!(
        fs::metadata(database_path(&f.project)).unwrap().len(),
        old_database.len()
    );
    assert!(f.placement.projects().owns_project(&f.project));
    assert!(f.lifecycle.has_pending_work());
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn actual_protected_topology_native_clone_and_independent_child_handoff() {
    use std::os::unix::fs::MetadataExt;
    const ISOLATED: &str = "SVODE_PROTECTED_TOPOLOGY_CLONE_FIXTURE";
    const URL: &str = "https://example.invalid/svode-topology-fixture";
    const CHILD_URL: &str = "https://example.invalid/svode-topology-child-fixture";
    let git = |directory: &Path, args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(directory)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    };
    if let Some(path) = std::env::var_os(ISOLATED) {
        let source = PathBuf::from(path).canonicalize().unwrap();
        assert!(source.is_dir());
        assert!(
            source
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("sv-topology-clone-")
        );
    } else {
        // The existing child clone contract intentionally permits only
        // HTTP(S)/SSH. As in local_process.rs, a process-local Git rewrite
        // keeps the actual clone entirely inside this isolated fixture.
        let parent = tempfile::Builder::new()
            .prefix("sv-topology-clone-")
            .tempdir_in("/tmp")
            .unwrap();
        let source = parent.path().join("origin");
        fs::create_dir(&source).unwrap();
        let mut source_config =
            scaffold::scaffold(&source, "Clone source", "", "", scaffold::Storage::Own).unwrap();
        let tracked = source.join("tracked");
        scaffold::scaffold(
            &tracked,
            "Tracked child",
            "",
            "",
            scaffold::Storage::Inherited,
        )
        .unwrap();
        source_config.spaces = Some(vec![svode_core::space_config::SpaceRef {
            id: "tracked".into(),
            path: "tracked".into(),
            repo: None,
            extensions: Default::default(),
        }]);
        svode_core::space_config::write(&source, &source_config).unwrap();
        git(&source, &["init", "-q"]);
        git(&source, &["config", "user.name", "Fixture"]);
        git(
            &source,
            &["config", "user.email", "fixture@example.invalid"],
        );
        git(
            &source,
            &[
                "add",
                "README.md",
                ".svode/config.json",
                "tracked/README.md",
                "tracked/.svode/config.json",
            ],
        );
        git(&source, &["commit", "-qm", "fixture"]);
        let child_source = parent.path().join("child-origin");
        scaffold::scaffold(
            &child_source,
            "Submodule child",
            "",
            "",
            scaffold::Storage::Own,
        )
        .unwrap();
        git(&child_source, &["init", "-q"]);
        git(&child_source, &["config", "user.name", "Fixture"]);
        git(
            &child_source,
            &["config", "user.email", "fixture@example.invalid"],
        );
        git(&child_source, &["add", "README.md", ".svode/config.json"]);
        git(&child_source, &["commit", "-qm", "fixture"]);
        git(
            &source,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--",
                child_source.to_str().unwrap(),
                "pending-module",
            ],
        );
        git(
            &source,
            &[
                "config",
                "-f",
                ".gitmodules",
                "submodule.pending-module.url",
                CHILD_URL,
            ],
        );
        source_config
            .spaces
            .as_mut()
            .unwrap()
            .push(svode_core::space_config::SpaceRef {
                id: "missing-module".into(),
                path: "pending-module".into(),
                repo: None,
                extensions: Default::default(),
            });
        // A declaration without an index gitlink is not sufficient
        // authority to replace even an empty placeholder.
        git(
            &source,
            &[
                "config",
                "-f",
                ".gitmodules",
                "submodule.fake.path",
                "pending-fake",
            ],
        );
        git(
            &source,
            &[
                "config",
                "-f",
                ".gitmodules",
                "submodule.fake.url",
                CHILD_URL,
            ],
        );
        source_config
            .spaces
            .as_mut()
            .unwrap()
            .push(svode_core::space_config::SpaceRef {
                id: "missing-fake".into(),
                path: "pending-fake".into(),
                repo: None,
                extensions: Default::default(),
            });
        svode_core::space_config::write(&source, &source_config).unwrap();
        git(
            &source,
            &["add", ".gitmodules", "pending-module", ".svode/config.json"],
        );
        git(&source, &["commit", "-qm", "missing registered module"]);
        let source = source.canonicalize().unwrap();
        let child_source = child_source.canonicalize().unwrap();
        let exact = format!(
            "{}::actual_protected_topology_native_clone_and_independent_child_handoff",
            module_path!().split_once("::").unwrap().1
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &exact, "--nocapture"])
            .env(ISOLATED, &source)
            .env("GIT_CONFIG_COUNT", "5")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.file://{}.insteadOf", source.display()),
            )
            .env("GIT_CONFIG_VALUE_0", URL)
            .env(
                "GIT_CONFIG_KEY_1",
                format!("url.file://{}.insteadOf", child_source.display()),
            )
            .env("GIT_CONFIG_VALUE_1", CHILD_URL)
            .env("GIT_CONFIG_KEY_2", "protocol.file.allow")
            .env("GIT_CONFIG_VALUE_2", "always")
            .env("GIT_CONFIG_KEY_3", "user.name")
            .env("GIT_CONFIG_VALUE_3", "Fixture")
            .env("GIT_CONFIG_KEY_4", "user.email")
            .env("GIT_CONFIG_VALUE_4", "fixture@example.invalid")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let f = RecoveryClaimFixture::new().await;
    registry::remove(&f.config, "unopened").unwrap();
    assert_eq!(
        f.placement.recover_prepared_startup().await.unwrap().state,
        svode_runtime::project_runtime::StartupRecoveryState::Clean
    );
    let url = URL.to_owned();
    let (client, server) = protected_topology_client(&f).await;
    let root = f.project.parent().unwrap().join("cloned");
    let project = client
        .call_keyed(
            RequestAddress::Host,
            "project_clone",
            object(json!({"url":url,"targetPath":root,"progressId":null})),
            client.operation_key(),
        )
        .await
        .unwrap();
    let address = f
        .host
        .local_project_address(project["id"].as_str().unwrap().to_owned());
    let target = RequestAddress::Project {
        project: address.clone(),
    };
    assert!(f.placement.serves(&root));
    assert!(database_path(&root).exists());
    assert!(database_path(&root.join("tracked")).exists());
    // The remaining mutations exercise the Local repository policy.
    // The clone already proved the process-local URL rewrite; do not ask
    // this isolated fixture to establish unrelated remote write authority.
    git(&root, &["remote", "remove", "origin"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    let child = root.join("independent");
    client
        .call_keyed(
            target.clone(),
            "git_clone_space",
            object(json!({"url":url,"targetPath":"independent","gitType":"independent","progressId":null})),
            client.operation_key(),
        )
        .await
        .unwrap();
    // The physical creator opened the verified store while its exact
    // claim/creation identity was held. No prospective child ID or
    // receipt/extra pool is required by the later registration.
    let registered = svode_core::page::registered_spaces(&root).unwrap();
    assert_eq!(registered.len(), 3);
    assert_eq!(registered[0].id, "tracked");
    let inode = fs::metadata(database_path(&child)).unwrap().ino();
    git(&child, &["remote", "remove", "origin"]);
    git(&child, &["config", "user.name", "Fixture"]);
    git(&child, &["config", "user.email", "fixture@example.invalid"]);
    client
        .call_keyed(
            target.clone(),
            "register_cloned_space",
            object(
                json!({"folderName":"independent","fallbackName":"Child","fallbackIcon":"",
            "url":url,"gitType":"independent"}),
            ),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(fs::metadata(database_path(&child)).unwrap().ino(), inode);
    // A genuinely missing registered independent child is likewise
    // materialized through the exclusive native creator, not a generic
    // recreation of a missing existing database.
    let mut config = svode_core::space_config::read(&root).unwrap();
    config
        .spaces
        .get_or_insert_default()
        .push(svode_core::space_config::SpaceRef {
            id: "missing".into(),
            path: "pending".into(),
            repo: Some(url.clone()),
            extensions: Default::default(),
        });
    let root_scope = RequestAddress::Space {
        project: address.clone(),
        space_id: None,
    };
    client
        .call(
            root_scope,
            "save_space_config",
            object(json!({"configData":config})),
        )
        .await
        .unwrap();
    assert!(!root.join("pending").exists());
    client
        .call_keyed(
            target.clone(),
            "clone_missing_space",
            object(json!({"spaceId":"missing","progressId":null})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert!(database_path(&root.join("pending")).exists());
    assert!(svode_core::routines::authority::storage_was_created(&root.join("pending")).unwrap());
    let module = root.join("new-module");
    client
        .call_keyed(
            target.clone(),
            "git_clone_space",
            object(json!({"url":CHILD_URL,"targetPath":"new-module","gitType":"submodule","progressId":null})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert!(module.join(".git").is_file());
    assert!(database_path(&module).exists());
    let module_db_inode = fs::metadata(database_path(&module)).unwrap().ino();
    git(&module, &["remote", "remove", "origin"]);
    git(&module, &["config", "user.name", "Fixture"]);
    git(
        &module,
        &["config", "user.email", "fixture@example.invalid"],
    );
    client
        .call_keyed(
            target.clone(),
            "register_cloned_space",
            object(
                json!({"folderName":"new-module","fallbackName":"Module","fallbackIcon":"",
                "url":CHILD_URL,"gitType":"submodule"}),
            ),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(
        fs::metadata(database_path(&module)).unwrap().ino(),
        module_db_inode
    );

    let fake = root.join("pending-fake");
    fs::create_dir(&fake).unwrap();
    let fake_inode = fake.metadata().unwrap().ino();
    assert!(
        client
            .call_keyed(
                target.clone(),
                "clone_missing_space",
                object(json!({"spaceId":"missing-fake","progressId":null})),
                client.operation_key(),
            )
            .await
            .is_err()
    );
    assert_eq!(fake.metadata().unwrap().ino(), fake_inode);
    assert!(fs::read_dir(&fake).unwrap().next().is_none());
    let unknown = root.join("unknown-module");
    fs::create_dir(&unknown).unwrap();
    let unknown_inode = unknown.metadata().unwrap().ino();
    assert!(client.call_keyed(
        target.clone(), "git_clone_space",
        object(json!({"url":CHILD_URL,"targetPath":"unknown-module","gitType":"submodule","progressId":null})),
        client.operation_key(),
    ).await.is_err());
    assert_eq!(unknown.metadata().unwrap().ino(), unknown_inode);
    assert!(fs::read_dir(&unknown).unwrap().next().is_none());
    let pending_module = root.join("pending-module");
    assert!(pending_module.is_dir());
    assert!(!pending_module.join(".git").exists());
    fs::write(pending_module.join("unrelated"), b"preserve").unwrap();
    assert!(
        client
            .call_keyed(
                target.clone(),
                "clone_missing_space",
                object(json!({"spaceId":"missing-module","progressId":null})),
                client.operation_key(),
            )
            .await
            .is_err()
    );
    assert_eq!(
        fs::read(pending_module.join("unrelated")).unwrap(),
        b"preserve"
    );
    fs::remove_file(pending_module.join("unrelated")).unwrap();
    client
        .call_keyed(
            target.clone(),
            "clone_missing_space",
            object(json!({"spaceId":"missing-module","progressId":null})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert!(pending_module.join(".git").is_file());
    assert!(database_path(&pending_module).exists());
    assert!(svode_core::routines::authority::storage_was_created(&pending_module).unwrap());
    let work = f
        .lifecycle
        .admit(Work::Operation {
            operation: "fixture_readback".into(),
            address: target,
        })
        .unwrap();
    drop(work);
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn actual_protected_topology_native_existing_folder_creation_and_reopen() {
    use std::os::unix::fs::MetadataExt;
    use svode_protocol::routing::names::OPEN_FOLDER_OPERATION;
    let f = RecoveryClaimFixture::new().await;
    registry::remove(&f.config, "unopened").unwrap();
    f.placement.recover_prepared_startup().await.unwrap();
    let (client, server) = protected_topology_client(&f).await;
    for folder in ["empty", "code", "repo"] {
        let path = f.project.with_file_name(folder);
        fs::create_dir(&path).unwrap();
        let inode = path.metadata().unwrap().ino();
        if folder != "empty" {
            fs::write(path.join("main.rs"), "fn main() {}").unwrap();
            fs::write(path.join("README.md"), "# My code").unwrap();
            fs::write(path.join(".gitignore"), "target/\n").unwrap();
        }
        let git = (folder == "repo").then(|| {
            init_tool_repository(&path);
            fs::read(path.join(".git/config")).unwrap()
        });
        let result = client
            .call_keyed(
                RequestAddress::Host,
                "create_project",
                object(json!({"name":"Existing","icon":"", "path":path, "description":null})),
                client.operation_key(),
            )
            .await
            .unwrap();
        assert_eq!(path.metadata().unwrap().ino(), inode);
        assert!(svode_core::routines::authority::storage_was_created(&path).unwrap());
        let db_inode = database_path(&path).metadata().unwrap().ino();
        assert_eq!(
            registry::find_by_path(&f.config, &path).unwrap().id,
            result["id"]
        );
        if let Some(config) = git {
            assert_eq!(fs::read(path.join(".git/config")).unwrap(), config);
        }
        if folder != "empty" {
            assert_eq!(fs::read(path.join("main.rs")).unwrap(), b"fn main() {}");
            assert_eq!(fs::read(path.join("README.md")).unwrap(), b"# My code");
            assert!(
                fs::read(path.join(".gitignore"))
                    .unwrap()
                    .starts_with(b"target/\n")
            );
        }
        let reopened = client
            .call_keyed(
                RequestAddress::Host,
                OPEN_FOLDER_OPERATION,
                object(json!({"path":path})),
                client.operation_key(),
            )
            .await
            .unwrap();
        assert_eq!(reopened["id"], result["id"]);
        assert_eq!(database_path(&path).metadata().unwrap().ino(), db_inode);
    }
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn actual_protected_topology_native_creation_rejects_replaced_or_appearing_root() {
    use svode_core::project::root::ProjectCreate;
    use svode_runtime::error::AppError;
    let f = RecoveryClaimFixture::new().await;
    registry::remove(&f.config, "unopened").unwrap();
    f.placement.recover_prepared_startup().await.unwrap();
    let before = fs::read(registry::file(&f.config)).unwrap();
    for (name, existing) in [("appeared", false), ("replaced", true)] {
        let path = f.project.with_file_name(name);
        let original = path.with_file_name("original");
        if existing {
            fs::create_dir(&path).unwrap();
        }
        let request = ProjectCreate {
            path: path.clone(),
            name: None,
            icon: None,
            description: None,
        };
        // The producer recheck runs after the original observation and
        // before any filesystem reservation, with the scan still held.
        let result = f
            .access
            .create_project_result::<AppError>(request, async {
                if existing {
                    fs::rename(&path, &original)?;
                }
                fs::create_dir(&path)?;
                fs::write(path.join("foreign"), "keep")?;
                Ok(())
            })
            .await;
        assert!(result.is_err());
        assert_eq!(fs::read(path.join("foreign")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        if existing {
            assert_eq!(fs::read_dir(original).unwrap().count(), 0);
        }
        assert_eq!(fs::read(registry::file(&f.config)).unwrap(), before);
    }
}

#[tokio::test]
async fn actual_protected_topology_native_existing_folder_refusals_and_rollback() {
    use std::os::unix::fs::symlink;
    use svode_protocol::routing::names::OPEN_FOLDER_OPERATION;
    let f = RecoveryClaimFixture::new().await;
    registry::remove(&f.config, "unopened").unwrap();
    f.placement.recover_prepared_startup().await.unwrap();
    let (client, server) = protected_topology_client(&f).await;
    let before = fs::read(registry::file(&f.config)).unwrap();
    let code = f.project.with_file_name("code");
    fs::create_dir(&code).unwrap();
    let config = fs::read(f.replacement.join(".svode/config.json")).unwrap();
    let expected = "project_folder_uninitialized";
    let result = client
        .call_keyed(
            RequestAddress::Host,
            OPEN_FOLDER_OPERATION,
            object(json!({"path":code})),
            client.operation_key(),
        )
        .await;
    assert!(
        matches!(result, Err(ChannelError::Operation(RuntimeError::Operation { ref code, ref evidence })) if code == expected && evidence["kind"] == expected),
        "{result:?}"
    );
    assert!(!database_path(&code).exists());
    assert!(fs::read_dir(&code).unwrap().next().is_none());
    for folder in [
        "empty-control",
        "control-alias",
        "broken",
        "gitignore",
        "partial",
        "invalid-repo",
        "detached",
        "nested",
        "existing",
    ] {
        let path = match folder {
            "nested" => f.replacement.join("child"),
            "existing" => f.replacement.clone(),
            _ => f.project.with_file_name(folder),
        };
        fs::create_dir_all(&path).unwrap();
        let control = path.join(".svode");
        match folder {
            "empty-control" => fs::create_dir(&control).unwrap(),
            "control-alias" => symlink(f.project.join(".svode"), &control).unwrap(),
            "broken" => symlink(path.join("missing"), &control).unwrap(),
            "gitignore" => fs::write(path.join(".gitignore"), "# svode:local:start\n").unwrap(),
            "partial" => {
                fs::create_dir(&control).unwrap();
                fs::write(database_path(&path), "old").unwrap();
            }
            "invalid-repo" => fs::write(path.join(".git"), "invalid").unwrap(),
            "detached" => {
                // Access succeeds, then the ordinary repository repair
                // refuses the detached checkout after exclusive mkdir.
                init_tool_repository(&path);
                for args in [
                    &["commit", "--allow-empty", "-qm", "Initial"][..],
                    &["checkout", "--detach", "-q"][..],
                ] {
                    assert!(
                        std::process::Command::new("git")
                            .arg("-C")
                            .arg(&path)
                            .args(args)
                            .status()
                            .unwrap()
                            .success()
                    );
                }
            }
            _ => {}
        }
        fs::write(path.join("keep"), "original").unwrap();
        let entries = || {
            fs::read_dir(&path)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let original = entries();
        let result = client
            .call_keyed(
                RequestAddress::Host,
                "create_project",
                object(json!({"name":"Refused","icon":"","path":path,"description":null})),
                client.operation_key(),
            )
            .await;
        assert!(result.is_err(), "{folder}: {result:?}");
        assert_eq!(entries(), original, "{folder}");
        assert_eq!(fs::read(path.join("keep")).unwrap(), b"original");
        assert_eq!(fs::read(registry::file(&f.config)).unwrap(), before);
        assert!(!f.placement.projects().owns_project(&path));
        if folder == "partial" {
            assert_eq!(fs::read(database_path(&path)).unwrap(), b"old");
        }
    }
    assert_eq!(
        fs::read(f.replacement.join(".svode/config.json")).unwrap(),
        config
    );
    assert!(!database_path(&f.replacement).exists());
    client.close().await.unwrap();
    server.await.unwrap();
}

async fn existing_registration_fixture() -> (RecoveryClaimFixture, u64) {
    use std::os::unix::fs::MetadataExt;
    use svode_core::{index::IndexKey, routines::store_state::RoutineStoreState};
    let f = RecoveryClaimFixture::new().await;
    registry::remove(&f.config, "unopened").unwrap();
    // Existing local bytes/authority from the isolated previous source,
    // not initialized by the accepting topology operation.
    let previous = RoutineStoreState::new();
    previous
        .get_or_create(&IndexKey::Root(f.replacement.clone()), &f.replacement)
        .await
        .unwrap();
    previous.close_all().await;
    let inode = fs::metadata(database_path(&f.replacement)).unwrap().ino();
    assert_eq!(
        f.placement.recover_prepared_startup().await.unwrap().state,
        svode_runtime::project_runtime::StartupRecoveryState::Clean
    );
    (f, inode)
}

#[tokio::test]
async fn actual_protected_home_waits_for_its_verified_registration_publication() {
    use std::os::unix::fs::MetadataExt;
    use svode_protocol::routing::names::{LOCAL_LAST_VIEW_OPERATION, SNAPSHOT_OPERATION};
    let (f, inode) = existing_registration_fixture().await;
    let (client, server) = protected_topology_client(&f).await;
    let projects = f.placement.projects();
    let mut topology = projects
        .begin_protected_topology(&f.replacement)
        .await
        .unwrap()
        .unwrap();
    topology.claim_existing_root().unwrap();
    let id = registry::register(&f.config, &f.replacement).unwrap();
    // The registry watcher can already wake Home, but the verified
    // registration inventory still precedes this ordinary open.
    {
        let home = client.call(
            RequestAddress::Host,
            LIST_LOCAL_PROJECTS_OPERATION,
            Map::new(),
        );
        let view = client.call(RequestAddress::Host, LOCAL_LAST_VIEW_OPERATION, Map::new());
        let snapshot = client.call(
            RequestAddress::Host,
            SNAPSHOT_OPERATION,
            object(json!({"address": f.host.local_project_address(id.clone())})),
        );
        tokio::pin!(home, view, snapshot);
        for request in [home.as_mut(), view.as_mut(), snapshot.as_mut()] {
            if let Ok(result) = tokio::time::timeout(Duration::from_millis(200), request).await {
                panic!("Home replied before registration was verified: {result:?}");
            }
        }
        topology.finish().await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), &mut home)
            .await
            .expect("Home did not follow publication")
            .unwrap();
        assert_eq!(reply.as_array().unwrap().len(), 1);
        assert_eq!(reply[0]["id"], id);
        assert_eq!(reply[0]["status"], "ready");
        let view = tokio::time::timeout(Duration::from_secs(5), &mut view)
            .await
            .unwrap()
            .unwrap();
        let registry = registry::read_existing(&f.config).unwrap();
        assert_eq!(
            view,
            json!({"lastView":registry.last_view, "lastActive":registry.last_active})
        );
        let snapshot = tokio::time::timeout(Duration::from_secs(5), &mut snapshot)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot, reply[0]);
    }
    assert_eq!(
        fs::metadata(database_path(&f.replacement)).unwrap().ino(),
        inode
    );
    assert!(!f.placement.serves(&f.replacement));
    // A real external edit has no pending verified publication to follow.
    registry::remove(&f.config, &id).unwrap();
    let refused = client
        .call(
            RequestAddress::Host,
            LIST_LOCAL_PROJECTS_OPERATION,
            Map::new(),
        )
        .await;
    assert!(
        matches!(
            refused,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ),
        "{refused:?}"
    );
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn actual_protected_home_refuses_failed_publication_and_rechecks_after_rollback() {
    use svode_protocol::routing::names::{LIST_OPERATION, LOCAL_RECHECK_OPERATION};
    let (f, _) = existing_registration_fixture().await;
    let (client, server) = protected_topology_client(&f).await;
    let projects = f.placement.projects();
    let mut topology = projects
        .begin_protected_topology(&f.replacement)
        .await
        .unwrap()
        .unwrap();
    topology.claim_existing_root().unwrap();
    // An unchanged catalogue remains readable during potentially slow preparation.
    let read = |name| client.call(RequestAddress::Host, name, Map::new());
    let unchanged =
        tokio::time::timeout(Duration::from_secs(5), read(LIST_LOCAL_PROJECTS_OPERATION))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(unchanged, json!([]));
    let id = registry::register(&f.config, &f.replacement).unwrap();
    {
        let addresses = read(LIST_OPERATION);
        tokio::pin!(addresses);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut addresses)
                .await
                .is_err()
        );
        // An unrelated external addition invalidates the entire publication.
        let other = registry::register(&f.config, &f.project).unwrap();
        assert!(topology.finish().await.is_err());
        let refused = tokio::time::timeout(Duration::from_secs(5), &mut addresses)
            .await
            .unwrap();
        assert!(
            matches!(
                refused,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ),
            "{refused:?}"
        );
        registry::remove(&f.config, &id).unwrap();
        assert!(matches!(
            read(LIST_LOCAL_PROJECTS_OPERATION).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        registry::remove(&f.config, &other).unwrap();
    }
    read(LOCAL_RECHECK_OPERATION).await.unwrap();
    assert_eq!(
        read(LIST_LOCAL_PROJECTS_OPERATION).await.unwrap(),
        json!([])
    );
    assert!(!f.placement.serves(&f.replacement));
    assert!(!f.placement.serves(&f.project));
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn actual_protected_topology_native_existing_verified_registration_preserves_db() {
    use std::os::unix::fs::MetadataExt;
    let (f, inode) = existing_registration_fixture().await;
    let (client, server) = protected_topology_client(&f).await;
    let selected = client
        .call_keyed(
            RequestAddress::Host,
            svode_protocol::routing::names::OPEN_FOLDER_OPERATION,
            object(json!({"path":f.replacement})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(
        fs::metadata(database_path(&f.replacement)).unwrap().ino(),
        inode
    );
    assert!(!f.placement.serves(&f.replacement));
    assert!(f.placement.projects().owns_project(&f.replacement));
    client
        .call_keyed(
            RequestAddress::Host,
            OPEN_OPERATION,
            object(json!({"path":f.replacement})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert!(f.placement.serves(&f.replacement));
    assert_eq!(
        fs::metadata(database_path(&f.replacement)).unwrap().ino(),
        inode
    );
    assert_eq!(
        registry::find_by_path(&f.config, &f.replacement)
            .unwrap()
            .id,
        selected["id"].as_str().unwrap()
    );
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn actual_prepared_child_alias_preserves_public_root_and_physical_data_owner() {
    use sqlx::{
        Connection,
        sqlite::{SqliteConnectOptions, SqliteConnection},
    };
    use svode_core::routines::{
        authority, model::ResolvedRoutineOwner, store_state::RoutineStoreState,
    };
    // Exercise the same exact native placement with/without its ordinary
    // served index. The explicitly addressed child is not a second Project.
    for served in [false, true] {
        let f = RecoveryClaimFixture::new().await;
        let root = &f.project;
        init_tool_repository(root);
        let child = root.join("child");
        let sibling = root.join("sibling");
        for (path, name) in [(&child, "Child"), (&sibling, "Sibling")] {
            scaffold::scaffold(path, name, "", "", scaffold::Storage::Own).unwrap();
        }
        let cfg = root.join(".svode/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
        config["spaces"] = json!([{"id":"child","path":"child"},{"id":"sibling","path":"sibling"}]);
        fs::write(cfg, serde_json::to_vec(&config).unwrap()).unwrap();
        let child_key = IndexKey::Space {
            project: root.clone(),
            space_id: "child".into(),
        };
        let sibling_key = IndexKey::Space {
            project: root.clone(),
            space_id: "sibling".into(),
        };
        let previous = RoutineStoreState::new();
        for (key, path) in [
            (IndexKey::Root(root.clone()), root),
            (child_key.clone(), &child),
            (sibling_key.clone(), &sibling),
        ] {
            previous.get_or_create(&key, path).await.unwrap();
        }
        previous.close_all().await;
        fs::write(child.join("alias.md"), "---\ntitle: Exact common alias\n---\nAlias content [sibling](../sibling/private.md) [local](local.md).\n").unwrap();
        fs::write(
            child.join("local.md"),
            "---\ntitle: Local alias link\n---\nLocal only.\n",
        )
        .unwrap();
        fs::write(
            child.join("rename-target.md"),
            "---\ntitle: Rename target\n---\nRename me.\n",
        )
        .unwrap();
        fs::write(
            child.join("rename-source.md"),
            "---\ntitle: Referring source\n---\n[local](rename-target.md)\n",
        )
        .unwrap();
        fs::write(
            sibling.join("private.md"),
            "---\ntitle: Exact common sibling\n---\nNot in alias. [child](../child/local.md) [rename](../child/rename-target.md)\n",
        )
        .unwrap();
        fs::write(
            root.join("private.md"),
            "---\ntitle: Exact common parent\n---\nNot in alias.\n",
        )
        .unwrap();
        assert_eq!(
            f.placement.recover_prepared_startup().await.unwrap().state,
            svode_runtime::project_runtime::StartupRecoveryState::Clean
        );
        if served {
            let claim = f.listener.owner().claim_project(root).unwrap();
            f.placement
                .projects()
                .open_claimed_project(&f.placement, root, claim)
                .await
                .unwrap();
            // Background reconciliation is maintenance Work, not the
            // public operation list. Wait on the actual served pools'
            // completed verification, never create an alternate test pool.
            let keys = [
                IndexKey::Root(root.clone()),
                child_key.clone(),
                sibling_key.clone(),
            ];
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    if f.placement
                        .projects()
                        .index()
                        .freshness(&keys)
                        .await
                        .is_ok_and(|freshness| freshness.verified_at.is_some())
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("actual served physical pools complete their preparation");
        }
        let registry_before = fs::read(registry::file(&f.config)).unwrap();
        let request = admitted_tool_request(&f, &child, None).await;
        assert_eq!(request.owner_project(), root);
        assert_eq!(request.target().project_path, child.to_string_lossy());
        assert_eq!(request.target().active_space_id, None);
        assert_eq!(request.uses_served_index(), served);
        let work = f.placement.git_service().local_turn_work();
        // Keep the debug test's poll frame from reserving a full tool
        // future at every call site. The server runs one call per task.
        let call = |name, args| {
            Box::pin(f.placement.call_admitted_local_tool(
                &request,
                None,
                work.as_ref(),
                name,
                args,
            ))
        };
        let info = call("get_project_info", json!({})).await;
        assert!(!info.is_error, "{info:?}");
        let info = info.structured_content.unwrap();
        assert_eq!(info["projectPath"], json!(child));
        assert_eq!(info["activeMcpSpaceId"], "root");
        assert_eq!(info["spaces"].as_array().unwrap().len(), 1);
        let read = call("read_page", json!({"path":"alias.md","spaceId":"root"})).await;
        assert!(!read.is_error, "{read:?}");
        assert!(
            read.structured_content.unwrap()["page"]["body"]
                .as_str()
                .unwrap()
                .contains("Alias content")
        );

        let search = call("search_pages", json!({"query":"Exact common"})).await;
        assert!(!search.is_error, "served={served}: {search:?}");
        let items = search.structured_content.unwrap();
        assert_eq!(items["items"].as_array().unwrap().len(), 1, "{items:?}");
        assert_eq!(items["items"][0]["spaceId"], Value::Null);
        assert_eq!(items["items"][0]["spaceName"], "Child");
        assert_eq!(items["items"][0]["spacePath"], json!(child));
        let knowledge = call(
            "search_knowledge",
            json!({"query":"Exact common","scope":"project"}),
        )
        .await;
        assert!(!knowledge.is_error, "{knowledge:?}");
        let result = knowledge.structured_content.unwrap();
        assert_eq!(result["scope"]["kind"], "project");
        assert_eq!(result["items"].as_array().unwrap().len(), 1, "{result:?}");
        assert_eq!(result["items"][0]["nodeId"], "page:root:alias.md");
        assert_eq!(result["items"][0]["source"]["spaceId"], Value::Null);
        assert_eq!(result["items"][0]["spaceName"], "Child");
        let neighbors = call(
            "get_knowledge_neighbors",
            json!({"nodeId":"page:root:alias.md"}),
        )
        .await;
        assert!(!neighbors.is_error, "{neighbors:?}");
        let result = neighbors.structured_content.unwrap();
        assert!(
            result["neighbors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|edge| edge["targetId"] == "page:root:local.md"
                    && edge["targetStatus"] == "ready"),
            "{result:?}"
        );
        assert!(
            result["neighbors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|edge| edge["targetUrl"] == "../sibling/private.md"
                    && edge["targetId"].is_null()
                    && edge["targetStatus"] == "broken"),
            "{result:?}"
        );
        let related = call("get_related_context", json!({"query":"Exact common"})).await;
        assert!(!related.is_error, "{related:?}");
        let related = related.structured_content.unwrap();
        assert_eq!(related["context"][0]["nodeId"], "page:root:alias.md");
        assert!(
            related["neighbors"]
                .as_array()
                .unwrap()
                .iter()
                .all(|n| !n["text"].as_str().unwrap().contains("page:child:"))
        );
        for (tool, args) in [
            (
                "read_page",
                json!({"spaceId":"sibling","path":"private.md"}),
            ),
            (
                "search_pages",
                json!({"spaceId":"child","query":"Exact common"}),
            ),
            (
                "get_knowledge_node",
                json!({"nodeId":"page:child:alias.md"}),
            ),
        ] {
            assert!(
                call(tool, args).await.is_error,
                "physical id must not readdress a public alias"
            );
        }

        // Exact existing route files of the selected inline Space's
        // actual Git repo, not parent content authority.
        let policy = svode_core::storage::routes::rewrite_managed_path_block(
            "# unrelated ignore\n",
            svode_core::storage::routes::LOCAL_PATHS_START,
            svode_core::storage::routes::LOCAL_PATHS_END,
            &std::collections::BTreeSet::from(["sibling/assets/image.png".to_string()]),
            false,
        );
        fs::write(root.join(".gitignore"), &policy).unwrap();
        let attr = "*.png -text\n";
        fs::write(root.join(".gitattributes"), attr).unwrap();
        let sibling_before = fs::read(sibling.join("private.md")).unwrap();
        let converted = call(
            "convert_to_collection",
            json!({"spaceId":"root","path":"local.md"}),
        )
        .await;
        assert!(!converted.is_error, "{converted:?}");
        let converted = converted.structured_content.unwrap();
        assert_eq!(converted["collectionPath"], "local");
        assert!(
            fs::read_to_string(child.join("alias.md"))
                .unwrap()
                .contains("(local/README.md)")
        );
        assert_eq!(
            fs::read(sibling.join("private.md")).unwrap(),
            sibling_before
        );
        assert!(
            converted["affectedProjectPaths"]
                .as_array()
                .unwrap()
                .iter()
                .all(|path| !path.as_str().unwrap().starts_with("child/"))
        );
        let read = call(
            "read_page",
            json!({"spaceId":"root","path":"rename-target.md"}),
        )
        .await;
        assert!(!read.is_error, "{read:?}");
        let source_version = read.structured_content.unwrap()["sourceVersion"].clone();
        let renamed = call("write_page",json!({"spaceId":"root","path":"rename-target.md","content":"Renamed in the alias","title":"New target","sourceVersion":source_version})).await;
        assert!(!renamed.is_error, "{renamed:?}");
        let renamed = renamed.structured_content.unwrap();
        let new_path = renamed["newPath"].as_str().expect("physical Page rename");
        assert!(!child.join("rename-target.md").exists());
        assert!(child.join(new_path).exists());
        let referring_source = fs::read_to_string(child.join("rename-source.md")).unwrap();
        assert!(
            svode_core::index::backlinks::parse_markdown_links(&referring_source)
                .iter()
                .any(|(target, _)| target == new_path),
            "link did not resolve to exact new path {new_path}: {referring_source}"
        );
        assert_eq!(
            fs::read(sibling.join("private.md")).unwrap(),
            sibling_before
        );
        assert_eq!(fs::read_to_string(root.join(".gitignore")).unwrap(), policy);
        assert_eq!(
            fs::read_to_string(root.join(".gitattributes")).unwrap(),
            attr
        );
        let collection = call("create_collection",json!({"title":"Tasks","spaceId":"root","parentPath":"","columns":[{"name":"reviewed","type":"text"}]})).await;
        assert!(!collection.is_error, "{collection:?}");
        let collection = collection.structured_content.unwrap();
        let path = collection["collectionPath"].as_str().unwrap();
        let definition = json!({"name":"Observe alias entry","enabled":true,"trigger":{"type":"event","event":"collection.entry_created"},"action":{"type":"update_properties","target":"trigger.entry","set":{"reviewed":"yes"}},"body":"Record entry."});
        let created = call("create_routine",json!({"spaceId":"root","collectionPath":path,"definition":definition,"confirmAutomaticExecution":true})).await;
        assert!(!created.is_error, "{created:?}");
        let created = created.structured_content.unwrap();
        let id = created["routineId"].as_str().unwrap();
        assert_eq!(created["owner"]["spaceId"], "root");
        assert_eq!(created["detail"]["owner"]["spaceId"], "root");
        let routine = call(
            "get_routine",
            json!({"spaceId":"root","collectionPath":path,"routineId":id}),
        )
        .await;
        assert!(!routine.is_error, "{routine:?}");
        let routine = routine.structured_content.unwrap();
        assert_eq!(routine["owner"]["spaceId"], "root");
        assert_eq!(routine["fingerprint"], created["fingerprint"]);
        let list = call(
            "list_routines",
            json!({"spaceId":"root","collectionPath":path}),
        )
        .await;
        assert!(!list.is_error, "{list:?}");
        assert_eq!(list.structured_content.unwrap()["owner"]["spaceId"], "root");
        // Only the physical child owner has separately granted local consent.
        authority::set_key(
            &child,
            &ResolvedRoutineOwner::indexed_collection_identity(&child_key, path),
            true,
        )
        .unwrap();
        let item = call("create_page",json!({"spaceId":"root","title":"Alias entry","parentPath":path,"content":"Native alias publication"})).await;
        assert!(!item.is_error, "{item:?}");
        let item = item.structured_content.unwrap();
        let item_path = item["path"].as_str().unwrap();
        assert!(child.join(item_path).is_file());
        assert!(!root.join(item_path).exists());
        let query = call(
            "query_collection_items",
            json!({"spaceId":"root","collectionPath":path}),
        )
        .await;
        assert!(!query.is_error, "{query:?}");
        assert_eq!(
            query.structured_content.unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let runtime = f
            .placement
            .projects()
            .bind_admitted_local_mcp_cache(&f.lifecycle, &request)
            .await
            .unwrap();
        let pool = runtime.index.existing_pool(&child_key).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pages WHERE file_path = ?")
            .bind(item_path)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert!(
            runtime
                .index
                .existing_pool(&IndexKey::Root(child.clone()))
                .await
                .is_none()
        );
        if !served {
            assert!(runtime.index.existing_pool(&sibling_key).await.is_none());
            assert!(
                runtime
                    .index
                    .existing_pool(&IndexKey::Root(root.clone()))
                    .await
                    .is_none()
            );
            assert!(!sibling.join(".svode/index.db").exists());
        }
        drop(pool);
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(database_path(&child))
                .read_only(true),
        )
        .await
        .unwrap();
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM routine_event_queue WHERE routine_id = ? AND entry_path = ? AND state = 'pending'").bind(id).bind(item_path).fetch_one(&mut db).await.unwrap();
        assert_eq!(events, 1);
        let updated = call("update_routine",json!({"spaceId":"root","collectionPath":path,"routineId":id,"expectedFingerprint":created["fingerprint"],"definition":{"name":"Updated alias entry","enabled":false,"trigger":{"type":"event","event":"collection.entry_created"},"action":{"type":"update_properties","target":"trigger.entry","set":{"reviewed":"yes"}},"body":"Updated."}})).await;
        assert!(!updated.is_error, "{updated:?}");
        let updated = updated.structured_content.unwrap();
        assert_eq!(updated["owner"]["spaceId"], "root");
        let deleted = call("delete_routine",json!({"spaceId":"root","collectionPath":path,"routineId":id,"expectedFingerprint":updated["fingerprint"]})).await;
        assert!(!deleted.is_error, "{deleted:?}");
        assert_eq!(
            deleted.structured_content.unwrap()["owner"]["spaceId"],
            "root"
        );
        db.close().await.unwrap();
        assert_eq!(
            fs::read(registry::file(&f.config)).unwrap(),
            registry_before
        );
        assert_eq!(f.placement.serves(root), served);
        // A replaced child cannot be read or written through this admitted alias.
        let moved = child.with_extension("old");
        fs::rename(&child, &moved).unwrap();
        scaffold::scaffold(&child, "Replacement child", "", "", scaffold::Storage::Own).unwrap();
        let denied = call("create_page", json!({"title":"Forbidden","parentPath":""})).await;
        assert!(denied.is_error, "{denied:?}");
        assert!(
            call("search_pages", json!({"query":"Alias"}))
                .await
                .is_error
        );
        assert!(!child.join("Forbidden.md").exists());
        fs::remove_dir_all(&child).unwrap();
        fs::rename(moved, &child).unwrap();
        drop(request);
        if served {
            f.placement
                .projects()
                .close_project(&f.placement, root, false)
                .await;
        }
        f.placement.projects().sessions().close(root).await;
    }
}

#[tokio::test]
async fn actual_prepared_retained_app_status_and_stop_use_original_work_after_close() {
    use svode_core::apps::manifest::{ValidatedRuntime, read_and_validate_manifest};
    use svode_runtime::apps::{control::ProcessControlAction, launch::LaunchRequest};
    use svode_tools::host::AppProcessTarget;
    let f = RecoveryClaimFixture::new().await;
    init_tool_repository(&f.project);
    let child = local_active_context::clean_open_project(&f).await;
    let app = child.join("retained");
    let other = child.join("unserved");
    let manifest = "runtime:\n  type: process\n  start:\n    argv: [/bin/sh, -c, 'echo started > starts.log; exec /bin/sleep 60']\n  url: http://127.0.0.1:1\n";
    for path in [&app, &other] {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("app.yaml"), manifest).unwrap();
    }
    let Some(Ok(ValidatedRuntime::Process(runtime))) = read_and_validate_manifest(&app).unwrap()
    else {
        panic!("fixture App declaration");
    };
    let target = AppProcessTarget {
        project_path: f.project.clone(),
        space_id: Some("child".into()),
        owner_path: app.clone(),
        runtime: runtime.clone(),
    };
    let admission = f
        .placement
        .admit_process_control(&f.lifecycle, &target, Some(ProcessControlAction::Start))
        .await
        .unwrap();
    // Launch through the real App state without waiting on a UI or a
    // readiness URL; the same Work and notifier belong to this admission.
    f.placement
        .projects()
        .apps()
        .launch_admitted(admission, runtime, LaunchRequest::InspectOrLaunch)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !app.join("starts.log").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(f.placement.projects().apps().retained_app(&f.project, &app));
    assert_eq!(f.lifecycle.status().work.len(), 1);
    f.placement
        .projects()
        .close_project_if(&f.placement, &f.project, false, || true)
        .await;
    assert!(!f.placement.serves(&f.project));
    assert!(f.placement.projects().apps().retained_app(&f.project, &app));
    assert_eq!(f.lifecycle.status().work.len(), 1);
    let request = admitted_tool_request(&f, &child, None).await;
    assert!(!request.uses_served_index());
    assert_eq!(request.owner_project(), f.project);
    let work = f.placement.git_service().local_turn_work();
    let call = |name, args| {
        f.placement
            .call_admitted_local_tool(&request, None, work.as_ref(), name, args)
    };
    let status = call(
        "get_app_status",
        json!({"ownerPath":"retained","spaceId":"root"}),
    )
    .await;
    assert!(!status.is_error, "{status:?}");
    let status = status.structured_content.unwrap();
    assert_eq!(status["ownerPath"], "retained");
    assert_eq!(status["spaceId"], "root");
    assert_ne!(status["state"], "not_running");
    for action in ["start", "restart", "rerun_setup"] {
        assert!(
            call(
                "control_app",
                json!({"ownerPath":"retained","action":action})
            )
            .await
            .is_error
        );
        assert!(
            call(
                "control_app",
                json!({"ownerPath":"unserved","action":action})
            )
            .await
            .is_error
        );
    }
    assert!(
        call("get_app_status", json!({"ownerPath":"unserved"}))
            .await
            .is_error
    );
    assert_eq!(
        fs::read_to_string(app.join("starts.log")).unwrap(),
        "started\n"
    );
    assert!(!other.join("starts.log").exists());
    let stop = call(
        "control_app",
        json!({"ownerPath":"retained","spaceId":"root","action":"stop"}),
    )
    .await;
    assert!(!stop.is_error, "{stop:?}");
    let stop = stop.structured_content.unwrap();
    assert_eq!(stop["state"], "stopped");
    assert_eq!(stop["spaceId"], "root");
    assert!(!f.placement.projects().apps().retained_app(&f.project, &app));
    assert!(!f.placement.serves(&f.project));
    drop(request);
    f.placement.projects().sessions().close(&f.project).await;
    assert!(f.lifecycle.status().work.is_empty());
}

#[tokio::test]
async fn actual_prepared_alias_unmapped_nested_source_never_adopts_parent_and_distinct_project_works()
 {
    use svode_core::routines::store_state::RoutineStoreState;
    for registered in [false, true] {
        let f = RecoveryClaimFixture::new().await;
        let root = &f.project;
        init_tool_repository(root);
        let child = root.join("child");
        let nested = child.join("nested");
        scaffold::scaffold(&child, "Child", "", "", scaffold::Storage::Own).unwrap();
        scaffold::scaffold(&nested, "Nested Project", "", "", scaffold::Storage::Own).unwrap();
        for (owner, id, path) in [(root, "child", "child"), (&child, "nested", "nested")] {
            let cfg = owner.join(".svode/config.json");
            let mut config: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
            config["spaces"] = json!([{"id":id,"path":path}]);
            fs::write(cfg, serde_json::to_vec(&config).unwrap()).unwrap();
        }
        fs::write(
            nested.join("distinct.md"),
            "---\ntitle: Distinct nested\n---\nNested source.\n",
        )
        .unwrap();
        let previous = RoutineStoreState::new();
        previous
            .get_or_create(&IndexKey::Root(root.clone()), root)
            .await
            .unwrap();
        previous
            .get_or_create(
                &IndexKey::Space {
                    project: root.clone(),
                    space_id: "child".into(),
                },
                &child,
            )
            .await
            .unwrap();
        if registered {
            registry::add(&f.config, "nested", nested.to_str().unwrap()).unwrap();
            previous
                .get_or_create(&IndexKey::Root(nested.clone()), &nested)
                .await
                .unwrap();
        }
        previous.close_all().await;
        assert_eq!(
            f.placement.recover_prepared_startup().await.unwrap().state,
            svode_runtime::project_runtime::StartupRecoveryState::Clean
        );
        if !registered {
            let request = admitted_tool_request(&f, &child, None).await;
            assert_eq!(request.owner_project(), root);
            let work = f.placement.git_service().local_turn_work();
            let denied = f
                .placement
                .call_admitted_local_tool(
                    &request,
                    None,
                    work.as_ref(),
                    "search_knowledge",
                    json!({"scope":"project","query":"Distinct"}),
                )
                .await;
            assert!(denied.is_error, "{denied:?}");
            let denied = f
                .placement
                .call_admitted_local_tool(
                    &request,
                    None,
                    work.as_ref(),
                    "create_page",
                    json!({"title":"Forbidden","parentPath":"","spaceId":"nested"}),
                )
                .await;
            assert!(denied.is_error, "{denied:?}");
            drop(request);
            f.placement.projects().sessions().close(root).await;
        } else {
            // Multiple registered owners overlap the alias candidate;
            // the original claim refuses before even admitting a request.
            use svode_runtime::mcp::context::{CallerPaths, resolve_context};
            let target = resolve_context(
                Some(&f.config),
                CallerPaths {
                    project_path: Some(&child),
                    caller_cwd: None,
                },
                || None,
            )
            .unwrap()
            .unwrap();
            assert!(
                f.placement
                    .projects()
                    .prepare_local_mcp_claim(&target)
                    .await
                    .is_err()
            );
        }
        assert!(!child.join(".svode/index.db").exists());
        assert!(!nested.join(".svode/index.db").exists());
        assert!(!nested.join("Forbidden.md").exists());
        let request = admitted_tool_request(&f, &nested, None).await;
        assert_eq!(request.owner_project(), nested);
        let work = f.placement.git_service().local_turn_work();
        let found = f
            .placement
            .call_admitted_local_tool(
                &request,
                None,
                work.as_ref(),
                "search_pages",
                json!({"query":"Distinct nested"}),
            )
            .await;
        assert!(!found.is_error, "{found:?}");
        let found = found.structured_content.unwrap();
        assert_eq!(found["items"].as_array().unwrap().len(), 1);
        assert_eq!(found["items"][0]["spaceId"], Value::Null);
        assert_eq!(found["items"][0]["spacePath"], json!(nested));
        drop(request);
        f.placement.projects().sessions().close(&nested).await;
    }
}

fn config_repair_git(root: &Path, args: &[&str], code: i32) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

#[tokio::test]
async fn protected_config_repair_finishes_last_conflict_without_push() {
    Box::pin(protected_config_repair_fixture(false)).await;
}

#[tokio::test]
async fn protected_config_repair_leaves_sibling_conflict_and_reopens_exact_source() {
    Box::pin(protected_config_repair_fixture(true)).await;
}

async fn protected_config_repair_fixture(sibling_conflict: bool) {
    use std::os::unix::fs::MetadataExt;
    use svode_core::routines::store_state::RoutineStoreState;
    use svode_protocol::routing::names::{
        LOCAL_CONFIG_REPAIR_READ, LOCAL_CONFIG_REPAIR_RESOLVE, LOCAL_SELECT_OPERATION,
        SNAPSHOT_OPERATION,
    };
    use svode_runtime::git::config_repair::CONFIG_PATH;

    let f = RecoveryClaimFixture::new().await;
    registry::add(&f.config, "neighbor", f.replacement.to_str().unwrap()).unwrap();
    let previous = RoutineStoreState::new();
    for root in [&f.project, &f.replacement] {
        previous
            .get_or_create(&IndexKey::Root(root.clone()), root)
            .await
            .unwrap();
    }
    previous.close_all().await;
    let db = fs::metadata(database_path(&f.project)).unwrap();
    let neighbor_db = fs::metadata(database_path(&f.replacement)).unwrap();
    let neighbor_config = fs::read(f.replacement.join(CONFIG_PATH)).unwrap();

    let root = &f.project;
    let git = |args: &[&str]| config_repair_git(root, args, 0);
    git(&["init", "-qb", "main"]);
    git(&["config", "user.name", "Protected repair fixture"]);
    git(&["config", "user.email", "repair@example.invalid"]);
    let mut config = svode_core::space_config::read(root).unwrap();
    let config_file = root.join(CONFIG_PATH);
    let sibling = root.join("sibling.md");
    fs::write(&sibling, b"base\n").unwrap();
    git(&["add", "--", CONFIG_PATH, "sibling.md"]);
    git(&["commit", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    // A real local remote makes an accidental push observable without
    // granting the repair any network credentials.
    let remote = f.project.parent().unwrap().join("remote");
    fs::create_dir(&remote).unwrap();
    config_repair_git(&remote, &["init", "--bare", "-qb", "main"], 0);
    git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&["push", "-u", "origin", "main"]);

    git(&["switch", "-qc", "incoming"]);
    config.name = "Incoming".into();
    svode_core::space_config::write(root, &config).unwrap();
    if sibling_conflict {
        fs::write(&sibling, b"theirs\n").unwrap();
    }
    git(&["commit", "-qam", "incoming"]);
    let incoming = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    config.name = "Mine".into();
    svode_core::space_config::write(root, &config).unwrap();
    if sibling_conflict {
        fs::write(&sibling, b"ours\n").unwrap();
    }
    git(&["commit", "-qam", "ours"]);
    let head = git(&["rev-parse", "HEAD"]);
    config_repair_git(root, &["merge", "incoming"], 1);
    let markers = fs::read(&config_file).unwrap();
    let sibling_before = fs::read(&sibling).unwrap();
    let stages = git(&["ls-files", "-u"]);
    assert_eq!(git(&["rev-parse", "MERGE_HEAD"]), incoming);
    let report = Box::pin(f.placement.recover_prepared_startup())
        .await
        .unwrap();
    assert_ne!(
        report.state,
        svode_runtime::project_runtime::StartupRecoveryState::Unknown
    );
    assert!(!f.placement.projects().startup_allows_path(root));
    assert!(f.placement.projects().startup_allows_path(&f.replacement));
    assert!(!root.join(".svode/index.db").exists());

    let (client, server) = protected_topology_client(&f).await;
    let address = f.host.local_project_address("unopened".into());
    let neighbor = f.host.local_project_address("neighbor".into());
    let neighbor_params = object(json!({"address":neighbor}));
    let neighbor_snapshot = client
        .call(
            RequestAddress::Host,
            SNAPSHOT_OPERATION,
            neighbor_params.clone(),
        )
        .await
        .unwrap();
    assert_eq!(neighbor_snapshot["id"], neighbor.project_id);
    assert_eq!(neighbor_snapshot["path"], json!(f.replacement));
    assert_eq!(neighbor_snapshot["status"], "ready");
    let saved = registry::resolve_id(&f.config, "unopened").unwrap();
    let params = |action: Value| {
        object(json!({
            "address": address, "expectedPath": saved.path,
            "expectedCanonical": root, "action": action,
        }))
    };
    let select = |record_open| {
        object(json!({
            "address": address, "expectedPath": saved.path, "recordOpen": record_open,
        }))
    };
    let chosen = client
        .call_keyed(
            RequestAddress::Host,
            LOCAL_SELECT_OPERATION,
            select(true),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(chosen["outcome"], "config_unreadable", "{chosen:?}");
    assert_eq!(chosen["project"]["configUnreadable"]["kind"], "conflict");
    let stamp = registry::resolve_id(&f.config, "unopened")
        .unwrap()
        .last_opened;
    assert!(!f.placement.serves(root));
    assert!(
        f.placement
            .admit_runtime_work(root, "background_index")
            .is_err()
    );
    assert!(
        f.placement
            .projects()
            .claimed_project_for_path(root)
            .is_none()
    );
    let ordinary_git = RequestAddress::Space {
        project: address.clone(),
        space_id: None,
    };
    assert!(
        client
            .call(
                ordinary_git.clone(),
                "git_status",
                object(json!({"remoteCounts":false})),
            )
            .await
            .is_err()
    );

    let status = client
        .call(
            RequestAddress::Host,
            LOCAL_CONFIG_REPAIR_READ,
            params(json!({"kind":"status"})),
        )
        .await
        .unwrap();
    assert_eq!(
        status["files"],
        json!([{"path":CONFIG_PATH,"state":"conflict"}])
    );
    let kinds = client
        .call(
            RequestAddress::Host,
            LOCAL_CONFIG_REPAIR_READ,
            params(json!({"kind":"conflict_kinds"})),
        )
        .await
        .unwrap();
    assert_eq!(kinds, json!([{"path":CONFIG_PATH,"kind":"text"}]));
    let proof = client
        .call(
            RequestAddress::Host,
            LOCAL_CONFIG_REPAIR_READ,
            params(json!({"kind":"native_path"})),
        )
        .await
        .unwrap();
    assert_eq!(proof["path"], json!(config_file));
    let conflict = client
        .call(
            RequestAddress::Host,
            LOCAL_CONFIG_REPAIR_READ,
            params(json!({"kind":"conflict_file"})),
        )
        .await
        .unwrap();
    assert_eq!(conflict["path"], CONFIG_PATH);
    let choices = vec!["ours"; conflict["places"]["places"].as_array().unwrap().len()];
    assert!(!choices.is_empty());
    let resolve = |version: &str| {
        params(
            json!({"kind":"resolve","resolution":{"type":"places","version":version,"choices":choices}}),
        )
    };
    let stale = client
        .call(
            RequestAddress::Host,
            LOCAL_CONFIG_REPAIR_RESOLVE,
            resolve("stale-version"),
        )
        .await
        .unwrap();
    assert_eq!(stale["type"], "unresolved", "{stale:?}");
    // Copying the marker bytes to another file cannot replay the version
    // observed for the original native file.
    let moved = root.join(".svode/fixture-original.json");
    fs::rename(&config_file, &moved).unwrap();
    fs::write(&config_file, &markers).unwrap();
    let moved_result = client
        .call(
            RequestAddress::Host,
            LOCAL_CONFIG_REPAIR_RESOLVE,
            resolve(conflict["version"].as_str().unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(moved_result["type"], "unresolved", "{moved_result:?}");
    assert_eq!(fs::read(&config_file).unwrap(), markers);
    fs::remove_file(&config_file).unwrap();
    for hard_link in [false, true] {
        if hard_link {
            fs::hard_link(&moved, &config_file).unwrap();
        } else {
            std::os::unix::fs::symlink(&moved, &config_file).unwrap();
        }
        assert!(
            client
                .call(
                    RequestAddress::Host,
                    LOCAL_CONFIG_REPAIR_READ,
                    params(json!({"kind":"native_path"}))
                )
                .await
                .is_err()
        );
        assert!(
            client
                .call(
                    RequestAddress::Host,
                    LOCAL_CONFIG_REPAIR_RESOLVE,
                    params(json!({"kind":"resolve","resolution":{"type":"side","side":"ours"}}))
                )
                .await
                .is_err()
        );
        assert_eq!(fs::read(&moved).unwrap(), markers);
        fs::remove_file(&config_file).unwrap();
    }
    fs::rename(moved, &config_file).unwrap();
    let observed = client
        .call(
            RequestAddress::Host,
            LOCAL_CONFIG_REPAIR_READ,
            params(json!({"kind":"conflict_file"})),
        )
        .await
        .unwrap();
    let resolution = resolve(observed["version"].as_str().unwrap());

    // Host dispatch does not convey repository authority to another
    // registered root or to a different resolution action.
    let mut wrong = resolution.clone();
    wrong.insert("expectedCanonical".into(), json!(f.replacement));
    assert!(
        client
            .call(RequestAddress::Host, LOCAL_CONFIG_REPAIR_RESOLVE, wrong)
            .await
            .is_err()
    );
    assert!(
        client
            .call(
                RequestAddress::Host,
                LOCAL_CONFIG_REPAIR_RESOLVE,
                params(json!({"kind":"resolve","resolution":{"type":"delete"}}))
            )
            .await
            .is_err()
    );
    assert!(
        client
            .call(
                RequestAddress::Host,
                LOCAL_CONFIG_REPAIR_READ,
                resolution.clone()
            )
            .await
            .is_err()
    );
    assert_eq!(fs::read(&config_file).unwrap(), markers);
    assert_eq!(git(&["ls-files", "-u"]), stages);
    assert_eq!(git(&["rev-parse", "HEAD"]), head);

    let result = client
        .call(
            RequestAddress::Host,
            LOCAL_CONFIG_REPAIR_RESOLVE,
            resolution.clone(),
        )
        .await
        .unwrap();
    assert_eq!(result["repairStatus"]["hasConflicts"], false, "{result:?}");
    assert_eq!(result["repairStatus"]["files"], json!([]));
    assert_eq!(svode_core::space_config::read(root).unwrap().name, "Mine");
    assert_eq!(fs::read(&sibling).unwrap(), sibling_before);
    if sibling_conflict {
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
        assert_eq!(git(&["rev-parse", "MERGE_HEAD"]), incoming);
        assert_eq!(
            git(&["ls-files", "-u", "--", "sibling.md"]),
            stages
                .lines()
                .filter(|line| line.ends_with("sibling.md"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(!git(&["ls-files", "-u"]).contains(CONFIG_PATH));
    } else {
        assert_eq!(result["type"], "resolved");
        assert!(git(&["ls-files", "-u"]).is_empty());
        assert_eq!(
            git(&["show", "-s", "--format=%P", "HEAD"]),
            format!("{head} {incoming}")
        );
    }
    let landed = git(&["rev-parse", "HEAD"]);
    assert_eq!(config_repair_git(&remote, &["rev-parse", "main"], 0), base);
    assert!(
        client
            .call(
                RequestAddress::Host,
                LOCAL_CONFIG_REPAIR_RESOLVE,
                resolution
            )
            .await
            .is_err()
    );
    assert_eq!(git(&["rev-parse", "HEAD"]), landed);
    assert!(f.placement.projects().startup_allows_path(root));
    assert!(!f.placement.serves(root));
    let opened = client
        .call_keyed(
            RequestAddress::Host,
            LOCAL_SELECT_OPERATION,
            select(false),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(opened["outcome"], "opened");
    let normal_status = client
        .call(
            ordinary_git,
            "git_status",
            object(json!({"remoteCounts":false})),
        )
        .await
        .unwrap();
    assert_eq!(normal_status["hasConflicts"], sibling_conflict);
    let snapshot = client
        .call(
            RequestAddress::Host,
            SNAPSHOT_OPERATION,
            object(json!({"address":address})),
        )
        .await
        .unwrap();
    assert_eq!(snapshot["name"], "Mine");
    assert_eq!(snapshot["path"], saved.path);
    assert!(snapshot.get("configUnreadable").is_none());
    assert_eq!(
        registry::resolve_id(&f.config, "unopened")
            .unwrap()
            .last_opened,
        stamp
    );
    assert_eq!(fs::metadata(database_path(root)).unwrap().ino(), db.ino());
    assert_eq!(
        fs::metadata(database_path(&f.replacement)).unwrap().ino(),
        neighbor_db.ino()
    );
    assert_eq!(
        fs::read(f.replacement.join(CONFIG_PATH)).unwrap(),
        neighbor_config
    );
    let neighbor_after = client
        .call(RequestAddress::Host, SNAPSHOT_OPERATION, neighbor_params)
        .await
        .unwrap();
    for field in ["id", "path", "status"] {
        assert_eq!(neighbor_after[field], neighbor_snapshot[field], "{field}");
    }
    assert!(f.placement.projects().startup_allows_path(&f.replacement));
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn protected_config_repair_rejects_lookalikes_and_ignores_missing_routine_history() {
    use svode_core::routines::store_state::RoutineStoreState;
    use svode_protocol::routing::names::{LOCAL_CONFIG_REPAIR_READ, LOCAL_CONFIG_REPAIR_RESOLVE};
    use svode_runtime::git::config_repair::CONFIG_PATH;

    let f = RecoveryClaimFixture::new().await;
    let root = &f.project;
    let original = fs::read(root.join(CONFIG_PATH)).unwrap();
    let previous = RoutineStoreState::new();
    previous
        .get_or_create(&IndexKey::Root(root.clone()), root)
        .await
        .unwrap();
    previous.close_all().await;
    let git = |args: &[&str]| config_repair_git(root, args, 0);
    git(&["init", "-qb", "main"]);
    git(&["config", "user.name", "Protected repair fixture"]);
    git(&["config", "user.email", "repair@example.invalid"]);
    git(&["add", "--", CONFIG_PATH]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "incoming"]);
    let mut incoming = svode_core::space_config::read(root).unwrap();
    incoming.name = "Incoming".into();
    svode_core::space_config::write(root, &incoming).unwrap();
    git(&["commit", "-qam", "incoming"]);
    git(&["switch", "-q", "main"]);
    incoming.name = "Mine".into();
    svode_core::space_config::write(root, &incoming).unwrap();
    git(&["commit", "-qam", "ours"]);
    let ours = fs::read(root.join(CONFIG_PATH)).unwrap();

    let pretend =
        b"<<<<<<< HEAD\n{\"name\":\"Mine\"}\n=======\n{\"name\":\"Incoming\"}\n>>>>>>> incoming\n";
    fs::write(root.join(CONFIG_PATH), pretend).unwrap();
    assert!(matches!(
        svode_core::space_config::read(root),
        Err(svode_core::space_config::SpaceConfigError::Unreadable(
            svode_core::space_config::Unreadable::Conflict
        ))
    ));
    f.placement.recover_prepared_startup().await.unwrap();
    let saved = registry::resolve_id(&f.config, "unopened").unwrap();
    let address = f.host.local_project_address(saved.id);
    let params = |action: Value| {
        object(json!({
            "address": address, "expectedPath": saved.path, "expectedCanonical": root, "action": action,
        }))
    };
    let (client, server) = protected_topology_client(&f).await;
    for bytes in [pretend.as_slice(), b"{".as_slice()] {
        fs::write(root.join(CONFIG_PATH), bytes).unwrap();
        for action in ["status", "conflict_kinds", "conflict_file", "native_path"] {
            assert!(
                client
                    .call(
                        RequestAddress::Host,
                        LOCAL_CONFIG_REPAIR_READ,
                        params(json!({"kind":action}))
                    )
                    .await
                    .is_err(),
                "{action}"
            );
        }
        assert!(
            client
                .call(
                    RequestAddress::Host,
                    LOCAL_CONFIG_REPAIR_RESOLVE,
                    params(json!({"kind":"resolve","resolution":{"type":"side","side":"ours"}}))
                )
                .await
                .is_err()
        );
        assert_eq!(fs::read(root.join(CONFIG_PATH)).unwrap(), bytes);
        assert!(git(&["ls-files", "-u"]).is_empty());
    }
    fs::write(root.join(CONFIG_PATH), ours).unwrap();
    config_repair_git(root, &["merge", "incoming"], 1);
    let stages = git(&["ls-files", "-u"]);
    let conflict = fs::read(root.join(CONFIG_PATH)).unwrap();
    assert_ne!(conflict, original);
    assert!(!stages.is_empty());
    fs::remove_file(database_path(root)).unwrap();
    let status = client
        .call(
            RequestAddress::Host,
            LOCAL_CONFIG_REPAIR_READ,
            params(json!({"kind":"status"})),
        )
        .await
        .unwrap();
    assert_eq!(status["hasConflicts"], true);
    let result = client
        .call(
            RequestAddress::Host,
            LOCAL_CONFIG_REPAIR_RESOLVE,
            params(json!({"kind":"resolve","resolution":{"type":"side","side":"ours"}})),
        )
        .await
        .unwrap();
    assert_eq!(result["repairStatus"]["hasConflicts"], false);
    assert_eq!(svode_core::space_config::read(root).unwrap().name, "Mine");
    assert!(git(&["ls-files", "-u"]).is_empty());
    assert!(!database_path(root).exists());
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn delegation_delivery_survives_local_detach_and_rejoins_on_owner_device() {
    tokio::time::timeout(Duration::from_secs(30), exercise_delegation())
        .await
        .unwrap();
}

async fn exercise_delegation() {
    use svode_core::runtime::identity::DeviceIdentity;
    use svode_protocol::{ClientClass, ClientHello, StreamQuery, stream::PositionedItem};
    use svode_runtime::channel::{ChannelStreamProvider, ResolvedAddress};

    use svode_protocol::{Capability, Projection};
    use svode_runtime::{Connection, agent_sessions::ActivityTarget};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let f = RecoveryClaimFixture::new().await;
    local_active_context::clean_open_project(&f).await;
    let target = RequestAddress::Project {
        project: f.host.local_project_address("unopened".into()),
    };
    let runtime = f.placement.agents().runtime();
    let launch = svode_agents::AcpLaunch {
        agent: "codex".into(),
        program: "scripted".into(),
        args: vec![],
        env: Default::default(),
        environment: None,
        cwd: f.project.clone(),
        acp_id_is_native: true,
        lists_catalog: false,
        read_only_open: false,
        reads_during_external_turn: false,
        writer_refusal: None,
        session_per_connection: false,
        keeps_loaded_sessions: false,
        draft_session: Default::default(),
    };
    let (io, agent) = tokio::io::duplex(32768);
    let id = runtime.attach_scripted(&launch, io);
    let (reader, mut out) = tokio::io::split(agent);
    let mut lines = BufReader::new(reader).lines();
    let (key, ()) = tokio::join!(runtime.new_session(id, &f.project, &[]), async {
        for result in [
            json!({"protocolVersion":1,"agentCapabilities":{}}),
            json!({"sessionId":"root"}),
        ] {
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
            out.write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    let key = key.unwrap();
    let (local, server) = local_active_context::connect_interface(&f).await;
    let cap = Capability::AgentSessions;
    assert!(
        local
            .hello()
            .capabilities
            .contains(&Capability::AgentDelegation)
    );
    assert!(
        local
            .follow(target.clone(), cap, key.origin_storage_key(), None)
            .await
            .is_err()
    );
    let opt_in = "agent_runtime_enable_delegation";
    assert!(
        local
            .call(
                target.clone(),
                "agent_runtime_cancel",
                object(json!({"session":key}))
            )
            .await
            .is_err()
    );
    local
        .call(RequestAddress::Host, opt_in, Default::default())
        .await
        .unwrap();
    let root = ActivityTarget {
        session: key.clone(),
        assignment: None,
    }
    .object();
    let mut stream = local
        .follow(target.clone(), cap, root.clone(), None)
        .await
        .unwrap();
    assert!(matches!(
        stream.next().await.unwrap(),
        Some(PositionedItem::Snapshot { .. })
    ));
    let update = |session: &str, value: Value| {
        format!(
            "{}\n",
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":value}})
        )
    };
    out.write_all(update("root",json!({"sessionUpdate":"subagent_update","sessionId":"kid","state":{"state":"running"},"capabilities":{"cancel":{}}})).as_bytes()).await.unwrap();
    let Some(PositionedItem::Delta { value, .. }) = stream.next().await.unwrap() else {
        panic!("assignment delta")
    };
    assert_eq!(value["change"], "assignment");
    let assignment = value["value"]["id"].as_str().unwrap().to_owned();
    // A draft's claim is not the interactive writer until its first prompt.
    let denied = local
        .call(
            target.clone(),
            "agent_runtime_child_cancel",
            object(json!({"session":key,"assignment":assignment,"child":"kid"})),
        )
        .await;
    assert!(
        matches!(denied, Err(ChannelError::Operation(RuntimeError::Operation { evidence, .. })) if evidence["code"] == "writer_required")
    );
    let turn = runtime
        .prompt(&key, &[svode_agents::prompt::PromptPart::text("delegate")])
        .unwrap();
    let request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(request["method"], "session/prompt");
    let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":{"stopReason":"end_turn"}});
    out.write_all(format!("{reply}\n").as_bytes())
        .await
        .unwrap();
    let mut receipt = runtime.interactive_session(&key).unwrap().latest.unwrap();
    assert_eq!(receipt.id, turn);
    assert_eq!(
        *receipt.settled.wait_for(Option::is_some).await.unwrap(),
        Some(svode_agents::status::StopReason::EndTurn)
    );
    let child = ActivityTarget {
        session: key.clone(),
        assignment: Some(assignment.clone()),
    }
    .object();
    let mut feed = local
        .follow(target.clone(), cap, child.clone(), None)
        .await
        .unwrap();
    assert!(matches!(
        feed.next().await.unwrap(),
        Some(PositionedItem::Snapshot { .. })
    ));
    out.write_all(update("kid",json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"Read","content":[{"type":"content","content":{"type":"text","text":"child result"}}]})).as_bytes()).await.unwrap();
    assert!(matches!(
        feed.next().await.unwrap(),
        Some(PositionedItem::Delta { .. })
    ));
    let resume = feed.resume_position();
    let details =
        |assignment: &str| object(json!({"session":key,"assignment":assignment,"itemId":"t"}));
    drop((stream, feed));
    // Dropping a stream only queues Stop. Round-trip a read before closing
    // the pipe so the server can finish writing its outstanding frames.
    let detail = local
        .call(
            target.clone(),
            "agent_runtime_child_detail",
            details(&assignment),
        )
        .await
        .unwrap();
    assert_eq!(detail["blocks"][0]["text"], "child result");
    local.close().await.unwrap();
    server.await.unwrap();
    assert!(f.lifecycle.status().work.iter().any(
        |w| matches!(&w.work,Work::Operation{operation,..} if operation=="agent_runtime_activity")
    ));
    assert!(runtime.release_session(&key).await.is_err());
    let permission = json!({"jsonrpc":"2.0","id":"late","method":"session/request_permission","params":{"sessionId":"kid","toolCall":{"toolCallId":"other","title":"Allow?"},"options":[{"optionId":"deny","name":"Deny","kind":"reject_once"}]}});
    out.write_all(format!("{permission}\n").as_bytes())
        .await
        .unwrap();
    let mut watch = runtime.watch(&key).unwrap();
    while watch.snapshot.pending.is_none() {
        watch.snapshot.apply(&watch.deltas.recv().await.unwrap());
    }
    drop(watch);
    let (io, server) = local_active_context::accepted_interface(&f).await;
    let remote = ChannelClient::connect_owner(
        io,
        ClientHello {
            client_class: ClientClass::Desktop,
            ..hello()
        },
        DeviceIdentity {
            id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
            name: "Remote".into(),
        },
        Some(f.host.identity().machine.id),
    )
    .await
    .unwrap();
    assert!(
        remote
            .hello()
            .capabilities
            .contains(&Capability::AgentDelegation)
    );
    remote
        .call(RequestAddress::Host, opt_in, Default::default())
        .await
        .unwrap();
    let mut feed = remote
        .follow(target.clone(), cap, child.clone(), resume)
        .await
        .unwrap();
    let Some(PositionedItem::Snapshot { value, .. }) = feed.next().await.unwrap() else {
        panic!("restored child snapshot")
    };
    assert_eq!(value["pending"]["child"], "kid");
    let mut stream = remote
        .follow(target.clone(), cap, root, None)
        .await
        .unwrap();
    let Some(PositionedItem::Snapshot { value, .. }) = stream.next().await.unwrap() else {
        panic!("restored root snapshot")
    };
    assert_eq!(value["pending"]["child"], "kid");
    let mut foreign = f.host.identity().owner();
    foreign.participant_id = "00000000-0000-4000-8000-000000000002".parse().unwrap();
    let forged = Connection::authenticated(Projection::Interface, foreign);
    assert!(
        ChannelStreamProvider::open(
            &f.placement,
            &forged,
            &ResolvedAddress::Project(f.project.clone()),
            cap,
            &StreamQuery::Positioned {
                object: child.clone(),
                after: None
            }
        )
        .await
        .is_err()
    );
    assert!(
        remote
            .follow(
                RequestAddress::Project {
                    project: f.host.local_project_address("other".into())
                },
                cap,
                child,
                None
            )
            .await
            .is_err()
    );
    assert!(
        remote
            .call(
                target.clone(),
                "agent_runtime_child_detail",
                details("stale")
            )
            .await
            .is_err()
    );
    let detail = remote
        .call(
            target.clone(),
            "agent_runtime_child_detail",
            details(&assignment),
        )
        .await
        .unwrap();
    assert_eq!(detail["blocks"][0]["text"], "child result");
    let answer = object(
        json!({"session":key,"interaction":value["pending"]["id"],"answer":{"type":"option","optionId":"deny"}}),
    );
    assert_eq!(
        remote
            .call(target.clone(), "agent_runtime_answer", answer.clone())
            .await
            .unwrap()["outcome"],
        "accepted"
    );
    assert_eq!(
        remote
            .call(target.clone(), "agent_runtime_answer", answer)
            .await
            .unwrap()["outcome"],
        "not_pending"
    );
    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(reply["id"], "late");
    let cancel = object(json!({"session":key,"assignment":assignment,"child":"kid"}));
    assert_eq!(
        remote
            .call(target.clone(), "agent_runtime_child_cancel", cancel.clone())
            .await
            .unwrap(),
        true
    );
    assert_eq!(
        remote
            .call(target.clone(), "agent_runtime_child_cancel", cancel)
            .await
            .unwrap(),
        false
    );
    let cancel: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(cancel["params"]["sessionId"], "kid");
    out.write_all(update("root",json!({"sessionUpdate":"subagent_update","sessionId":"kid","state":{"state":"idle","stopReason":"cancelled"}})).as_bytes()).await.unwrap();
    while let Some(PositionedItem::Delta { value, .. }) = stream.next().await.unwrap() {
        if value["value"]["state"]["idle"] == "cancelled" {
            break;
        }
    }
    drop((stream, feed));
    remote
        .call(target, "agent_runtime_child_detail", details(&assignment))
        .await
        .unwrap();
    remote.close().await.unwrap();
    server.await.unwrap();
    assert!(!f.lifecycle.status().work.iter().any(
        |w| matches!(&w.work, Work::Operation{operation,..} if operation=="agent_runtime_activity")
    ));
    runtime.release_session(&key).await.unwrap();
    f.placement.projects().close_all(&f.placement).await;
}
