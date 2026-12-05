use super::*;
use crate::ssh::catalog::MachineCatalog;
use svode_core::index::resolver::SpaceStatus;
use svode_core::runtime::identity::MachineIdentity;
use svode_runtime::channel::SignalNotification;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};

#[tokio::test(flavor = "multi_thread")]
async fn prepared_catalogue_reads_host_and_keeps_saved_remote_copy_separate() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(30), async {
        let fixture = tempfile::Builder::new().prefix("sv-hcat-").tempdir_in("/tmp").unwrap();
        let root = fixture.path();
        let home = root.join("home");
        #[cfg(target_os = "macos")]
        let config = home.join("Library/Application Support/svode-test");
        #[cfg(target_os = "linux")]
        let config = home.join("config/svode-test");
        fs::create_dir_all(&config).unwrap();
        let project = root.join("project");
        scaffold::scaffold(&project, "Local project", "", "", scaffold::Storage::Own).unwrap();
        let alias = root.join("alias");
        symlink(&project, &alias).unwrap();
        registry::add(&config, "same-id", project.to_str().unwrap()).unwrap();
        registry::add(&config, "alias", alias.to_str().unwrap()).unwrap();
        registry::add(&config, "missing", root.join("missing").to_str().unwrap()).unwrap();
        let before = fs::read(registry::file(&config)).unwrap();
        let routes = RemoteRoutes::client_only(config.clone());
        assert!(matches!(routes.refresh_local_catalogue().await, Err(RuntimeError::RuntimeUnavailable)));
        let startup = svode_runtime::local::lock_startup(&config).await.unwrap();
        fs::write(startup.directory().join("demand.json"), serde_json::to_vec(&json!({
            "paths": [],
            "guarantees": Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager,
                action: OwnerAction::ConfigureSupervisor,
            }
        })).unwrap()).unwrap();
        drop(startup);
        let mut server = Command::new(&binary)
            .arg("--serve-on-demand")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn().unwrap();
        let host = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(host) = routes.local_host(local::LocalHostIntent::JoinOnly).await {
                    break host;
                }
                assert!(server.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.unwrap();

        let records = host.registered_projects().await.unwrap();
        let first = records.iter().find(|item| item.address.project_id == "same-id").unwrap();
        let local_projects = routes.refresh_local_catalogue().await.unwrap();
        let registered = host.registered_snapshot(&first.address).await.unwrap();
        assert_eq!(registered.name, "Local project");
        assert_eq!(registered.id, "same-id");
        assert_eq!(registered.path, svode_core::system_path::user_facing_path(&project));
        assert_eq!(local_projects.len(), 3);
        let same_alias = local_projects.iter().find(|row| row.id == "alias").unwrap();
        assert_eq!(same_alias.path, svode_core::system_path::user_facing_path(&alias));
        assert_eq!(same_alias.name, registered.name);
        assert_eq!(local_projects.iter().find(|row| row.id == "missing").unwrap().status, SpaceStatus::Missing);

        let remote = ProjectAddress {
            machine_id: uuid::Uuid::new_v4(),
            project_id: "same-id".into(),
        };
        let device = root.join("desktop");
        fs::create_dir(&device).unwrap();
        let catalog = MachineCatalog::new(&device);
        catalog.save_machine(MachineIdentity {
            id: remote.machine_id,
            name: "Saved server".into()
        }, "owner@offline.invalid".into()).unwrap();
        let mut remote_snapshot = registered.clone();
        remote_snapshot.name = "Remote project".into();
        catalog.save_project(remote.clone(), remote_snapshot).unwrap();
        let saved_file = device.join("ssh-machines.json");
        let before_remote = fs::read(&saved_file).unwrap();
        let rows = catalog.with_saved_projects(local_projects);
        let remote_row = rows.iter().find(|row| row.name == "Remote project").unwrap();
        let remote_key = project_key(&remote);
        assert_eq!(remote_row.id, remote_key);
        assert_eq!(remote_row.path, remote_key);
        assert_eq!(remote_row.machine_name.as_deref(), Some("Saved server"));
        assert_eq!(rows.iter().find(|row| row.id == "same-id").unwrap().name, "Local project");
        assert!(matches!(host.registered_snapshot(&remote).await, Err(RuntimeError::AddressDenied)));
        assert!(routes.window("home").is_none());
        assert!(!project.join(".svode/index.db").exists());
        assert!(!project.join(".svode/routines.db").exists());
        assert!(!config.join(".rt/service.json").exists());
        assert_eq!(fs::read(registry::file(&config)).unwrap(), before);
        assert_eq!(fs::read(&saved_file).unwrap(), before_remote);

        host.set_catalogue_interest(true).await.unwrap();
        registry::remove(&config, "alias").unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), host.next_host_signal()).await.unwrap().unwrap(),
            SignalNotification::Changed { address: RequestAddress::Host, name, evidence }
                if name == "projects:changed" && evidence.is_null()
        ));
        assert_eq!(host.list_registered_projects().await.unwrap().len(), 2);
        assert_eq!(fs::read(&saved_file).unwrap(), before_remote);

        server.kill().await.unwrap();
        drop(host);
        assert!(matches!(routes.refresh_local_catalogue().await, Err(RuntimeError::RuntimeUnavailable)));
        // The config and project still exist: absence of the verified server
        // is not resolved by a client-local read or a fresh runtime launch.
        assert_eq!(registry::read(&config).unwrap().spaces.len(), 2);
        assert!(!svode_runtime::local::server_lease_held(&config).await.unwrap());
        assert_eq!(fs::read(&saved_file).unwrap(), before_remote);
    }).await.expect("bounded registered catalogue fixture");
}
