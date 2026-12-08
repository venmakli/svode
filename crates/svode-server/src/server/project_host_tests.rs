use std::fs;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_core::project::{registry, scaffold};
use svode_core::routines::storage::database_path;
use svode_runtime::RuntimeError;
use svode_runtime::channel::{
    ChannelClient, ChannelError, ChannelResources, RequestAddress, serve_channel_with_registry,
};
use svode_runtime::lifecycle::{STOP_OPERATION, Work};
use svode_runtime::local::{self, LocalError, LocalOwner, LocalStart, Placement};
use svode_runtime::project_open::{LIST_LOCAL_PROJECTS_OPERATION, OPEN_OPERATION};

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
        matches!(result, Err(ChannelError::Operation(RuntimeError::Operation { ref code, .. })) if code == "routine_startup_recovery_fenced"),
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

        // Exercise the already-existing protected open only to obtain an
        // actual served fixture and native lease for the remaining checks.
        // It can open the index, but the protected Routine store must not
        // create a missing first-open database. Recovery-only claiming an
        // unopened project belongs to a separate slice.
        access.open_startup_project(&project, owner.claim_project(&project).unwrap()).await.unwrap();
        assert!(placement.serves(&project));
        assert!(placement.projects().owns_project(&project));
        assert_eq!(owner.project_owner(&project).unwrap(), Some(owner.identity()));
        assert!(index_db.is_file());
        let key = IndexKey::Root(project.clone());
        assert!(placement.projects().routines().get_or_create(&key, &project).await.is_err());
        assert!(!routine_db.exists());

        let scope = RequestAddress::Space { project: address.clone(), space_id: None };
        let read = client.call(scope.clone(), "get_space_config", Map::new()).await.unwrap();
        assert_eq!(read["name"], "Prepared");
        let mut changed = read;
        changed["name"] = json!("Must not be written");
        fenced(client.call(scope, "save_space_config", object(json!({"configData": changed}))).await);
        assert!(matches!(placement.admit_runtime_work(&project, "background_sync"), Err(RuntimeError::Operation {ref code,..}) if code == "routine_startup_recovery_fenced"));
        assert!(matches!(lifecycle.admit_in_project(Work::AgentTurn { agent: "fixture".into(), session: None, cwd: project.clone() }, Some(address.clone())), Err(RuntimeError::Operation {ref code,..}) if code == "routine_startup_recovery_fenced"));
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
        assert!(!routine_db.exists());
        client.close().await.unwrap();
        server.await.unwrap();
        // No product shutdown or successful fence release is implied by
        // dropping this isolated fixture at the end of the test.
    }).await.expect("bounded elected server prepared placement fixture");
}
