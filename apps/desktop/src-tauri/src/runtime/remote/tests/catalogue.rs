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

#[tokio::test(flavor = "multi_thread")]
async fn prepared_home_retains_one_host_and_relays_catalogue_until_detached() {
    use svode_runtime::lifecycle::local_automation::{
        LOCAL_AUTOMATION_CONTEXT, LocalAutomationContext,
    };
    use svode_runtime::local::control::{LocalControl, status};
    use svode_runtime::signals::SignalScope;

    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(35), async {
        let fixture = tempfile::Builder::new()
            .prefix("sv-home-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = fixture.path();
        let home = root.join("home");
        #[cfg(target_os = "macos")]
        let config = home.join("Library/Application Support/svode-test");
        #[cfg(target_os = "linux")]
        let config = home.join("config/svode-test");
        fs::create_dir_all(&config).unwrap();
        let project = root.join("registered");
        scaffold::scaffold(&project, "Registered", "", "", scaffold::Storage::Own).unwrap();
        registry::add(&config, "registered", project.to_str().unwrap()).unwrap();
        let routes = RemoteRoutes::client_only(config.clone());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let signals = crate::runtime::RuntimeSignals::default();
        signals.subscribe_for_test("home", SignalScope::Host, move |body| {
            let value = body.deserialize::<Value>().unwrap();
            let _ = sender.send(value);
            Ok(())
        });
        assert!(matches!(
            routes
                .retain_local_home(local::LocalHostIntent::JoinOnly, |_| {})
                .await,
            Err(RuntimeError::RuntimeUnavailable)
        ));
        let startup = svode_runtime::local::lock_startup(&config).await.unwrap();
        fs::write(
            startup.directory().join("demand.json"),
            serde_json::to_vec(&json!({
                "paths": [],
                "guarantees": Guarantees {
                    mode: RuntimeMode::OnDemand,
                    supervisor: Supervisor::Detached,
                    last_logout: LoginSurvival::Unknown,
                    boot_start: BootStart::NotStarted,
                    condition: HostCondition::NoUserManager,
                    action: OwnerAction::ConfigureSupervisor,
                }
            }))
            .unwrap(),
        )
        .unwrap();
        drop(startup);

        let mut server = Command::new(&binary)
            .arg("--serve-on-demand")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let control = LocalControl::new(config.clone(), "home-observer");
        let observer = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(Some(client)) = control.join_only().await {
                    break client;
                }
                assert!(server.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        const WAIT: Duration = Duration::from_secs(5);
        let context = || async {
            let value = observer
                .call(RequestAddress::Host, LOCAL_AUTOMATION_CONTEXT, Map::new())
                .await
                .unwrap();
            serde_json::from_value::<LocalAutomationContext>(value).unwrap()
        };
        let next_registry_signal = |signal: Option<Value>| {
            signal == Some(json!({"name": "projects:changed", "payload": null}))
        };

        // Catalogue-only access neither opens a project nor enrols an
        // automation hold, even when the server is running.
        assert_eq!(routes.refresh_local_catalogue().await.unwrap().len(), 1);
        assert_eq!(context().await.active_connections, 0);
        routes
            .retain_local_home(
                local::LocalHostIntent::JoinOnly,
                signals.home_catalogue_delivery(),
            )
            .await
            .unwrap();
        assert!(next_registry_signal(
            tokio::time::timeout(WAIT, events.recv()).await.unwrap()
        ));
        let retained = routes.retained_local_home().await.unwrap();
        routes
            .retain_local_home(local::LocalHostIntent::JoinOnly, |_| {
                panic!("not a second Home owner")
            })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(
            &retained,
            &routes.retained_local_home().await.unwrap()
        ));
        let eligible = context().await;
        assert_eq!(eligible.active_connections, 1);
        assert_eq!(eligible.candidates.len(), 1);
        assert_eq!(eligible.candidates[0].address.project_id, "registered");
        assert!(routes.window("home").is_none());
        assert!(status(&observer).await.unwrap().work.is_empty());

        registry::add(&config, "missing", root.join("missing").to_str().unwrap()).unwrap();
        assert!(next_registry_signal(
            tokio::time::timeout(WAIT, events.recv()).await.unwrap()
        ));
        assert_eq!(routes.refresh_local_catalogue().await.unwrap().len(), 2);
        assert!(Arc::ptr_eq(
            &retained,
            &routes.retained_local_home().await.unwrap()
        ));
        assert_eq!(context().await.active_connections, 1);
        assert_eq!(context().await.candidates.len(), 2);
        let before_detach = fs::read(registry::file(&config)).unwrap();

        routes.detach_local_home().await;
        assert!(routes.retained_local_home().await.is_none());
        // Even outstanding read-only route clones cannot retain a dead
        // app lifecycle connection after the explicit detach.
        tokio::time::timeout(WAIT, async {
            while context().await.active_connections != 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(retained.list_registered_projects().await.is_err());
        assert!(context().await.candidates.is_empty());
        assert_eq!(fs::read(registry::file(&config)).unwrap(), before_detach);
        assert_eq!(routes.refresh_local_catalogue().await.unwrap().len(), 2);
        assert_eq!(context().await.active_connections, 0);
        assert!(!project.join(".svode/index.db").exists());
        assert!(!project.join(".svode/routines.db").exists());
        assert!(!config.join(".rt/service.json").exists());
        while events.try_recv().is_ok() {}
        registry::remove(&config, "missing").unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(800), events.recv())
                .await
                .is_err()
        );

        // A separately admitted Home connection can be stopped explicitly;
        // lossy signal forwarding invalidates but does not resurrect it.
        routes
            .retain_local_home(
                local::LocalHostIntent::JoinOnly,
                signals.home_catalogue_delivery(),
            )
            .await
            .unwrap();
        assert!(next_registry_signal(
            tokio::time::timeout(WAIT, events.recv()).await.unwrap()
        ));
        assert_eq!(context().await.active_connections, 1);
        assert!(matches!(
            control.stop(None).await.unwrap(),
            Some(svode_runtime::lifecycle::StopOutcome::Stopping)
        ));
        assert!(
            tokio::time::timeout(WAIT, server.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(next_registry_signal(
            tokio::time::timeout(WAIT, events.recv()).await.unwrap()
        ));
        assert!(routes.retained_local_home().await.is_none());
        assert!(matches!(
            routes.refresh_local_catalogue().await,
            Err(RuntimeError::RuntimeUnavailable)
        ));
        assert!(control.join_only().await.unwrap().is_none());
        routes.detach_local_home().await;
    })
    .await
    .expect("bounded prepared Home connection fixture");
}
