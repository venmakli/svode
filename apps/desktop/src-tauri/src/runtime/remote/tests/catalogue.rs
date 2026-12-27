use super::*;
use crate::ssh::catalog::MachineCatalog;
use svode_core::index::resolver::SpaceStatus;
use svode_core::runtime::identity::MachineIdentity;
use svode_protocol::SignalNotification;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};

#[tokio::test(flavor = "multi_thread")]
async fn prepared_catalogue_reads_host_and_keeps_saved_remote_copy_separate() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(30), async {
        let fixture = tempfile::Builder::new().prefix("sv-hcat-").tempdir_in("/tmp").unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let home = root.join("home");
        #[cfg(target_os = "macos")]
        let config = home.join("Library/Application Support/svode-test");
        #[cfg(target_os = "linux")]
        let config = home.join("config/svode-test");
        fs::create_dir_all(&config).unwrap();
        let project = root.join("project");
        scaffold::scaffold(&project, "Local project", "", "", scaffold::Storage::Own).unwrap();
        let second = root.join("second");
        scaffold::scaffold(&second, "Local project", "", "", scaffold::Storage::Own).unwrap();
        registry::add(&config, "same-id", project.to_str().unwrap()).unwrap();
        registry::add(&config, "second-id", second.to_str().unwrap()).unwrap();
        registry::add(&config, "missing", root.join("missing").to_str().unwrap()).unwrap();
        let before = fs::read(registry::file(&config)).unwrap();
        let routes = RemoteRoutes::client_only(config.clone());
        assert!(matches!(routes.refresh_local_catalogue().await, Err(RuntimeError::RuntimeUnavailable)));
        ensure_server_profile(&config);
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
        let second_copy = local_projects.iter().find(|row| row.id == "second-id").unwrap();
        assert_eq!(second_copy.path, svode_core::system_path::user_facing_path(&second));
        assert_eq!(second_copy.name, registered.name);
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
        assert!(!config.join(".rt/service.json").exists());
        assert_eq!(fs::read(registry::file(&config)).unwrap(), before);
        assert_eq!(fs::read(&saved_file).unwrap(), before_remote);

        host.set_catalogue_interest(true).await.unwrap();
        registry::remove(&config, "second-id").unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), host.next_host_signal()).await.unwrap().unwrap(),
            SignalNotification::Changed { address: RequestAddress::Host, name, evidence }
                if name == "projects:changed" && evidence.is_null()
        ));
        assert!(matches!(
            host.list_registered_projects().await,
            Err(RuntimeError::AddressDenied)
        ));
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
    use svode_protocol::routing::names::LOCAL_AUTOMATION_CONTEXT;
    use svode_runtime::lifecycle::local_automation::LocalAutomationContext;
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
            if value["name"] == "projects:changed" {
                let _ = sender.send(value);
            }
            Ok(())
        });
        assert!(matches!(
            routes
                .retain_local_home(
                    local::LocalHostIntent::JoinOnly,
                    &crate::mcp::active::ActiveProjectState::new(),
                    |_| {}
                )
                .await,
            Err(RuntimeError::RuntimeUnavailable)
        ));
        ensure_server_profile(&config);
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
        let read_context = || async {
            let value = observer
                .call(RequestAddress::Host, LOCAL_AUTOMATION_CONTEXT, Map::new())
                .await?;
            Ok::<_, svode_runtime::channel::ChannelError>(
                serde_json::from_value::<LocalAutomationContext>(value).unwrap(),
            )
        };
        let context = || async { read_context().await.unwrap() };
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
                &crate::mcp::active::ActiveProjectState::new(),
                signals.home_catalogue_delivery(),
            )
            .await
            .unwrap();
        assert!(next_registry_signal(
            tokio::time::timeout(WAIT, events.recv()).await.unwrap()
        ));
        let retained = routes.retained_local_home().await.unwrap();
        routes
            .retain_local_home(
                local::LocalHostIntent::JoinOnly,
                &crate::mcp::active::ActiveProjectState::new(),
                |_| panic!("not a second Home owner"),
            )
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
        // Protected startup refuses to adopt unverified external registry edits
        // while keeping the retained Home connection attached.
        assert!(matches!(
            routes.refresh_local_catalogue().await,
            Err(RuntimeError::AddressDenied)
        ));
        assert!(Arc::ptr_eq(
            &retained,
            &routes.retained_local_home().await.unwrap()
        ));
        let before_detach = fs::read(registry::file(&config)).unwrap();

        routes.detach_local_home().await;
        assert!(routes.retained_local_home().await.is_none());
        // Even outstanding read-only route clones cannot retain a dead
        // app lifecycle connection after the explicit detach.
        tokio::time::timeout(WAIT, async {
            loop {
                match read_context().await {
                    Ok(state) if state.active_connections == 0 => break,
                    // The observer can race peer shutdown. While the hold is
                    // live, the unverified registry above must still be denied.
                    Err(svode_runtime::channel::ChannelError::Operation(
                        RuntimeError::AddressDenied,
                    )) => {}
                    other => panic!("unexpected context during Home detach: {other:?}"),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(retained.list_registered_projects().await.is_err());
        assert!(context().await.candidates.is_empty());
        assert_eq!(fs::read(registry::file(&config)).unwrap(), before_detach);
        assert!(matches!(
            routes.refresh_local_catalogue().await,
            Err(RuntimeError::AddressDenied)
        ));
        assert_eq!(context().await.active_connections, 0);
        assert!(!project.join(".svode/index.db").exists());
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
                &crate::mcp::active::ActiveProjectState::new(),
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

#[tokio::test(flavor = "multi_thread")]
async fn prepared_home_provisioning_keeps_clone_credential_workflow_on_one_admitted_host() {
    use std::os::unix::fs::PermissionsExt;

    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(40), async {
        let fixture = tempfile::Builder::new().prefix("sv-hclone-").tempdir_in("/tmp").unwrap();
        let root = fixture.path();
        let home = root.join("home");
        #[cfg(target_os = "macos")]
        let config = home.join("Library/Application Support/svode-test");
        #[cfg(target_os = "linux")]
        let config = home.join("config/svode-test");
        fs::create_dir_all(&config).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        let origin = root.join("origin");
        scaffold::scaffold(&origin, "Clone source", "", "", scaffold::Storage::Own).unwrap();
        fs::write(origin.join("Note.md"), b"exact synthetic clone bytes").unwrap();
        let real = svode_core::page::dates::detect_git_binary().unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "."][..],
            &["-c", "user.name=Fixture", "-c", "user.email=fixture@invalid.test", "commit", "-qm", "seed"][..],
        ] {
            assert!(std::process::Command::new(&real).arg("-C").arg(&origin).args(args)
                .env("HOME", &home).env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig")).status().unwrap().success());
        }
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let url = "https://fixture.invalid/home-clone.git";
        // No network access: refuse only this synthetic URL until the host
        // saves a genuine Git credential, then clone the exact local source.
        svode_testkit::write_executable(&bin.join("git"), format!(r#"#!/bin/sh
case "$PWD $*" in
  *lost-create*" init --object-format="*|*" clone "*lost-clone)
    echo "$*" >> "$HOME/effects"
    for i in $(seq 1 500); do
      if [ -f "$HOME/release" ]; then break; fi
      sleep 0.02
    done
    ;;
esac
if [ "$3" = clone ] && [ "$6" = {url} ]; then
  if [ ! -s "$HOME/.git-credentials" ]; then echo 'Authentication failed for synthetic repository' >&2; exit 128; fi
  exec '{}' "$1" "$2" "$3" "$4" "$5" 'file://{}' "$7"
fi
exec '{}' "$@"
"#, real.display(), origin.display(), real.display())).unwrap();
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()))).unwrap();
        let routes = RemoteRoutes::client_only(config.clone());
        let target = root.join("clone");
        let clone_params = json!({"url":url,"targetPath":target,"progressId":null});
        let plan_params = json!({"remoteUrl":url,"targetPath":target});
        let forbidden = root.join("not-created");
        let create_params = json!({"name":"Not created","icon":"","description":null,"path":forbidden});
        assert!(matches!(routes.try_local_home_provisioning("create_project", &create_params, None, None).await, Err(RuntimeError::RuntimeUnavailable)));
        assert!(!forbidden.exists());
        ensure_server_profile(&config);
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
        let mut server = Command::new(&binary).arg("--serve-on-demand")
            .env("HOME", &home).env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
            .env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
            .env("PATH", path).stdout(Stdio::null()).kill_on_drop(true).spawn().unwrap();
        // A different admitted host channel keeps the server alive: the
        // workflow must not fall back to this or a new short JoinOnly route.
        let observer = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(host) = routes.local_host(local::LocalHostIntent::JoinOnly).await { break host; }
                assert!(server.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.unwrap();
        assert!(matches!(routes.try_local_home_provisioning("create_project", &create_params, None, None).await, Err(RuntimeError::RuntimeUnavailable)));
        assert!(!forbidden.exists());
        routes.retain_local_home(local::LocalHostIntent::JoinOnly, &crate::mcp::active::ActiveProjectState::new(), |_| {}).await.unwrap();
        let retained = routes.retained_local_home().await.unwrap();
        assert!(matches!(routes.try_local_home_provisioning("project_clone", &clone_params, None, Some(1)).await, Err(RuntimeError::AddressDenied)));
        assert!(matches!(routes.try_local_home_provisioning("project_clone", &json!({"url":url,"targetPath":"svode-remote:fixture"}), None, None).await, Err(RuntimeError::AddressDenied)));
        assert!(matches!(routes.try_local_home_provisioning("project_clone", &clone_params, None, None).await, Err(RuntimeError::Operation { ref code,.. }) if code=="git_auth_required"));
        assert!(!target.exists());
        assert!(observer.provisioning_call("git_credential_plan_clone", plan_params.clone(), None).await.is_err());
        let plan=routes.try_local_home_provisioning("git_credential_plan_clone", &plan_params, None, None).await.unwrap().unwrap();
        let mut check=plan_params;
        check["planId"]=plan["planId"].clone();
        let mut save=check.clone();
        save["username"]=json!("fixture-user");
        save["password"]=json!("synthetic-token");
        assert!(observer.provisioning_call("git_credential_save_clone", save.clone(), None).await.is_err());
        assert!(!home.join(".git-credentials").exists());
        assert_eq!(routes.try_local_home_provisioning("git_credential_save_clone", &save, None, None).await.unwrap(), Some(Value::Null));
        assert_eq!(routes.try_local_home_provisioning("git_credential_check_clone", &check, None, None).await.unwrap(), Some(json!("saved")));
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        let progress = svode_runtime::stream::Stream::new(move |message| {
            let _ = send.send(serde_json::from_str::<Value>(&message).unwrap());
            false // Only the progress consumer disappears. The original reply still wins.
        });
        let clone=routes.try_local_home_provisioning("project_clone", &clone_params, Some(&progress), None).await.unwrap().unwrap();
        assert_eq!(receive.try_recv().unwrap()["spacePath"],json!(target));
        assert_eq!(fs::read(target.join("Note.md")).unwrap(),b"exact synthetic clone bytes");
        assert!(Arc::ptr_eq(&retained, &routes.retained_local_home().await.unwrap()));
        // Successful explicit clone prepares the served copy for the host's
        // LFS materializer. Unlike passive catalogue/hold admission this may
        // initialize stores, but must not implicitly open a client window.
        assert!(routes.window("home").is_none());
        let clone_address=retained.registered_projects().await.unwrap().into_iter().find(|row| row.address.project_id==clone["id"].as_str().unwrap()).unwrap().address;
        // Exercise removal on a separate newly created, unserved project.
        // The explicit clone starts independent background index work; it
        // would be wrong to replay a denied removal while that work lives.
        let created=routes.try_local_home_provisioning("create_project", &create_params, None, None).await.unwrap().unwrap();
        let address=retained.registered_projects().await.unwrap().into_iter().find(|row| row.address.project_id==created["id"].as_str().unwrap()).unwrap().address;
        assert!(forbidden.join(".svode/config.json").exists());
        assert_eq!(routes.try_local_home_provisioning("delete_project", &json!({"id":address.project_id,"deleteFiles":true}), None, None).await.unwrap(), Some(Value::Null));
        retained.check_local_removal(&address, Some(&forbidden)).await.unwrap();
        assert!(!forbidden.exists());
        assert!(target.exists());
        routes.detach_local_home().await;
        assert!(routes.retained_local_home().await.is_none());
        assert!(matches!(routes.try_local_home_provisioning("create_project", &create_params, None, None).await, Err(RuntimeError::RuntimeUnavailable)));
        assert!(matches!(routes.try_local_home_provisioning("git_credential_check_clone", &check, None, None).await, Err(RuntimeError::RuntimeUnavailable)));
        assert!(!forbidden.exists());
        let registrations=observer.registered_projects().await.unwrap();
        assert_eq!(registrations.len(),1);
        assert_eq!(registrations[0].address,clone_address);
        lost_home_responses(&routes,&observer,root,&home,url,&clone_address).await;
        assert!(!config.join(".rt/service.json").exists());
        server.kill().await.unwrap();
    }).await.expect("bounded retained Home provisioning fixture");
}

async fn lost_home_responses(
    routes: &RemoteRoutes,
    observer: &local::LocalHostRoute,
    root: &Path,
    home: &Path,
    url: &str,
    clone_address: &ProjectAddress,
) {
    assert!(matches!(
        routes.check_home_creation("create_space", None).await,
        Err(RuntimeError::AddressDenied)
    ));
    for (operation, after_registration) in [
        ("create_project", false),
        ("project_clone", false),
        ("create_project", true),
        ("project_clone", true),
    ] {
        let retained = routes
            .retain_local_home(
                local::LocalHostIntent::JoinOnly,
                &crate::mcp::active::ActiveProjectState::new(),
                |_| {},
            )
            .await
            .unwrap();
        let creating = operation == "create_project";
        let parent = root.join(if after_registration {
            "after"
        } else {
            "before"
        });
        fs::create_dir_all(&parent).unwrap();
        let path = parent.join(if creating {
            "lost-create"
        } else {
            "lost-clone"
        });
        let params = if creating {
            json!({"name":"Clone source","icon":"","description":null,"path":path})
        } else {
            json!({"url":url,"targetPath":path,"progressId":null})
        };
        let effects = home.join("effects");
        let release = home.join("release");
        let entered = async {
            while !effects.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let key = if after_registration {
            // Stop polling the original reply at the Git gate. Drop it
            // only once an independent observer sees the registration.
            let client = routes.join_local_channel().await.unwrap().unwrap();
            let key = client.operation_key();
            let request = client.call_keyed(
                RequestAddress::Host,
                operation,
                params.as_object().unwrap().clone(),
                key,
            );
            tokio::pin!(request);
            tokio::select! {
                _ = entered => {},
                result = &mut request => panic!("missing Git gate: {result:?}"),
            }
            fs::write(&release, []).unwrap();
            loop {
                let rows = observer.registered_projects().await.unwrap();
                if path.exists()
                    && rows.iter().any(|row| {
                        Path::new(&row.path).canonicalize().unwrap() == path.canonicalize().unwrap()
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            client.disconnect();
            key
        } else {
            let request = routes.try_local_home_provisioning(operation, &params, None, None);
            tokio::pin!(request);
            tokio::select! {
                _ = entered => {},
                result = &mut request => panic!("missing Git gate: {result:?}"),
            }
            retained.disconnect_for_test();
            let Err(RuntimeError::CreationOutcomeUnknown { key }) = request.await else {
                panic!("lost Home response did not retain the key")
            };
            assert_eq!(
                routes
                    .check_home_creation(operation, Some(key))
                    .await
                    .unwrap()["status"],
                "running"
            );
            fs::write(&release, []).unwrap();
            key
        };
        let read = || routes.check_home_creation(operation, Some(key));
        let result = loop {
            let result = read().await.unwrap();
            if result["status"] != "running" {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(result["status"], "completed", "{result:?}");
        let unauthorized = routes.join_local_channel().await.unwrap().unwrap();
        assert!(matches!(
            unauthorized
                .operation_outcome(
                    RequestAddress::Project {
                        project: clone_address.clone()
                    },
                    operation,
                    key
                )
                .await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        // A second read on another Home channel must be idempotent.
        routes
            .retained_local_home()
            .await
            .unwrap()
            .disconnect_for_test();
        assert_eq!(read().await.unwrap(), result);
        assert_eq!(
            routes.check_home_creation(operation, None).await.unwrap()["status"],
            "unknown"
        );
        let mut other = key;
        other.instance_id = uuid::Uuid::new_v4();
        assert_eq!(
            routes
                .check_home_creation(operation, Some(other))
                .await
                .unwrap()["status"],
            "unknown"
        );
        other = key;
        other.key = uuid::Uuid::new_v4();
        assert_eq!(
            routes
                .check_home_creation(operation, Some(other))
                .await
                .unwrap()["status"],
            "unknown"
        );
        let wrong_operation = if creating {
            "project_clone"
        } else {
            "create_project"
        };
        assert_eq!(
            routes
                .check_home_creation(wrong_operation, Some(key))
                .await
                .unwrap()["status"],
            "unknown"
        );
        let rows = observer.registered_projects().await.unwrap();
        let id = result["value"]["id"].as_str().unwrap();
        let canonical = path.canonicalize().unwrap();
        assert_eq!(
            rows.iter()
                .filter(|row| Path::new(&row.path).canonicalize().unwrap() == canonical)
                .count(),
            1
        );
        assert!(rows.iter().any(|row| row.address.project_id == id
            && Path::new(&row.path).canonicalize().unwrap() == canonical));
        assert_eq!(
            Path::new(result["value"]["path"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            canonical
        );
        assert!(path.join(".svode/config.json").is_file());
        assert_eq!(fs::read_to_string(&effects).unwrap().lines().count(), 1);
        fs::remove_file(effects).unwrap();
        fs::remove_file(release).unwrap();
    }
}
