//! Native Client Only Git parity with an isolated installation. The actual
//! server owns the repositories; external Git commands only create or inspect
//! the fixture, never stand in for a Desktop command.
use super::*;
use svode_core::git::policy::GitUserPolicy;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};

fn package() -> tauri::PackageInfo {
    tauri::PackageInfo {
        name: "git fixture".into(),
        version: env!("CARGO_PKG_VERSION").parse().unwrap(),
        authors: "",
        description: "",
        crate_name: "",
    }
}
fn host_git(home: &Path, repo: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().into()
}

async fn host_call(routes: &RemoteRoutes, window: &str, operation: &str, params: Value) -> Value {
    routes
        .try_host_settings(window, operation, &params, None, &package())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_git_identity_versions_and_transfer_share_one_owner() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(90), async {
        let fixture = tempfile::Builder::new().prefix("sv-git-").tempdir_in("/tmp").unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let home = root.join("home");
        #[cfg(target_os = "macos")]
        let config = home.join("Library/Application Support/svode-test");
        #[cfg(target_os = "linux")]
        let config = home.join("config/svode-test");
        fs::create_dir_all(&config).unwrap();
        fs::write(home.join(".gitconfig"), "[user]\n  name = Local Fixture\n  email = local@example.invalid\n").unwrap();
        let first_path = root.join("first");
        let second_path = root.join("second");
        for (id, repo) in [("one", &first_path), ("two", &second_path)] {
            scaffold::scaffold(repo, "Same project", "", "", scaffold::Storage::Own).unwrap();
            host_git(&home, repo, &["init","-q"]);
            svode_core::git::ops::ensure_svode_gitignore(repo).unwrap();
            let notes = repo.join("notes");
            scaffold::scaffold(&notes, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
            scaffold::connect_child(repo, "notes", "Notes", "", None).unwrap();
            fs::write(notes.join("Page.md"), format!("Original {id}\n")).unwrap();
            host_git(&home, repo, &["add","--all"]);
            host_git(&home, repo, &["commit","-qm","Fixture"]);
            registry::add(&config,id,repo.to_str().unwrap()).unwrap();
        }
        let child = first_path.join("independent");
        scaffold::scaffold(&child, "Independent", "", "", scaffold::Storage::Inherited).unwrap();
        host_git(&home,&child,&["init","-q"]);
        svode_core::git::ops::ensure_svode_gitignore(&child).unwrap();
        host_git(&home,&child,&["config","user.name","Child original"]);
        fs::write(child.join("Child.md"), "Independent original\n").unwrap();
        host_git(&home,&child,&["add","--all"]);
        host_git(&home,&child,&["commit","-qm","Child fixture"]);
        scaffold::connect_child(&first_path, "independent", "Independent", "", None).unwrap();
        let ignore = first_path.join(".gitignore");
        let mut ignores = fs::read_to_string(&ignore).unwrap();
        ignores.push_str("\n/independent/\n");
        fs::write(&ignore,ignores).unwrap();
        host_git(&home,&first_path,&["add","--all"]);
        host_git(&home,&first_path,&["commit","-qm","Register child"]);
        let bare = root.join("origin.git");
        fs::create_dir(&bare).unwrap();
        host_git(&home,&bare,&["init","--bare","-q"]);
        host_git(&home,&first_path,&["remote","add","origin",bare.to_str().unwrap()]);
        host_git(&home,&first_path,&["push","-u","origin","HEAD"]);
        let branch = host_git(&home,&first_path,&["branch","--show-current"]);
        let second_head = host_git(&home,&second_path,&["rev-parse","HEAD"]);

        let routes = RemoteRoutes::client_only(config.clone());
        let startup_complete = routes.begin_local_home_startup().unwrap();
        assert!(routes.begin_local_home_startup().is_none());
        assert!(tokio::time::timeout(Duration::from_millis(30),routes.try_host_settings("home","git_check_availability",&json!({}),None,&package())).await.is_err());
        startup_complete.send_replace(true);
        assert!(matches!(routes.try_host_settings("home","get_git_identity",&json!({}),None,&package()).await,Err(RuntimeError::RuntimeUnavailable)));
        assert!(matches!(routes.try_host_settings("home","git_check_availability",&json!({}),None,&package()).await,Err(RuntimeError::Operation { code, .. }) if code == "LOCAL_HOME_CONNECTION_UNAVAILABLE"));
        assert!(matches!(routes.local_host(local::LocalHostIntent::JoinOnly).await, Err(RuntimeError::RuntimeUnavailable)));
        ensure_server_profile(&config);
        let startup = svode_runtime::local::lock_startup(&config).await.unwrap();
        fs::write(startup.directory().join("demand.json"),serde_json::to_vec(&json!({
            "paths": [],
            "guarantees": Guarantees {
                mode: RuntimeMode::OnDemand, supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown, boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager, action: OwnerAction::ConfigureSupervisor,
            }
        })).unwrap()).unwrap();
        drop(startup);
        let mut server = Command::new(&binary)
            .arg("--serve-on-demand")
            .env("HOME",&home)
            .env("XDG_CONFIG_HOME",home.join("config"))
            .env("XDG_DATA_HOME",home.join("data"))
            .env("SVODE_PRODUCT_IDENTIFIER","svode-test")
            .env("GIT_CONFIG_GLOBAL",home.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM","1")
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn().unwrap();
        let observer = tokio::time::timeout(Duration::from_secs(10),async {
            loop {
                if let Ok(host) = routes.local_host(local::LocalHostIntent::JoinOnly).await { break host; }
                assert!(server.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.unwrap();

        let initial = host_call(&routes,"home","get_git_identity",json!({})).await;
        assert_eq!(initial["global"]["email"],"local@example.invalid");
        let change=json!({"name":"Updated Local","email":"updated@example.invalid","expectedFingerprint":initial["fingerprint"]});
        assert!(matches!(routes.try_host_settings("home","set_git_identity",&change,None,&package()).await,Err(RuntimeError::RuntimeUnavailable)));
        let signals = crate::runtime::RuntimeSignals::default();
        let (send,mut events)=tokio::sync::mpsc::unbounded_channel();
        signals.subscribe_for_test("home", SignalScope::Host, move |body| {
            let value=body.deserialize::<Value>().unwrap();
            if value["name"]=="git-identity:global-changed" { let _=send.send(value); }
            Ok(())
        });
        routes.retain_local_home(local::LocalHostIntent::JoinOnly, &crate::mcp::active::ActiveProjectState::new(), signals.home_catalogue_delivery()).await.unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(5),events.recv()).await.unwrap(),Some(json!({"name":"git-identity:global-changed","payload":null})));
        // The ambient external route cannot determine authority for these
        // unqualified own-installation calls.
        let external_key=routes.prepare_copy(ProjectAddress {machine_id:uuid::Uuid::new_v4(),project_id:"one".into()},Arc::new(|| panic!("own Git config must not connect an external copy")));
        let external=routes.project_copy(&external_key).unwrap();
        routes.bind("external",external.clone());
        let updated=host_call(&routes,"external","set_git_identity",change.clone()).await;
        assert_eq!(updated["status"],"updated");
        assert_eq!(updated["canonical"]["global"]["email"],"updated@example.invalid");
        assert_eq!(tokio::time::timeout(Duration::from_secs(5),events.recv()).await.unwrap(),Some(json!({"name":"git-identity:global-changed","payload":null})));
        assert_eq!(host_call(&routes,"home","set_git_identity",json!({"name":"Stale","email":"stale@example.invalid","expectedFingerprint":initial["fingerprint"]})).await["status"],"conflict");
        assert_eq!(host_git(&home,&home,&["config","--global","user.email"]),"updated@example.invalid");
        assert!(matches!(routes.try_host_settings("external","get_git_identity",&json!({}),external.copy_session(),&package()).await,Err(RuntimeError::CapabilityUnavailable)));
        assert!(matches!(routes.try_host_settings("external","git_check_availability",&json!({}),Some(external.copy_session().unwrap()+1),&package()).await,Err(RuntimeError::RuntimeRestarted)));
        assert_eq!(host_call(&routes,"external","git_check_availability",json!({})).await["git"],true);
        assert!(host_call(&routes,"home","git_agent_rules",json!({})).await.is_string());

        let alias = root.join("alias");
        symlink(&first_path,&alias).unwrap();
        let first = routes.open_local_project("first",routes.local_host(local::LocalHostIntent::JoinOnly).await.unwrap(),alias.clone()).await.unwrap();
        let same = routes.open_local_project("same",routes.local_host(local::LocalHostIntent::JoinOnly).await.unwrap(),first_path.clone()).await.unwrap();
        let second = routes.open_local_project("second",routes.local_host(local::LocalHostIntent::JoinOnly).await.unwrap(),second_path.clone()).await.unwrap();
        assert_eq!(first.address,same.address);
        assert_ne!(first.address,second.address);
        assert_eq!(first.connect().await.unwrap().hello().instance_id,second.connect().await.unwrap().hello().instance_id);
        let first_channel=first.connect().await.unwrap();
        // A broken Home stream must restore both the global write route
        // and its signal subscription without reopening this project.
        let lost = routes.retained_local_home().await.unwrap();
        lost.disconnect_for_test();
        for _ in 0..2 {
            assert_eq!(tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap(),
                Some(json!({"name":"git-identity:global-changed","payload":null})));
        }
        let rejoined = routes.retained_local_home().await.unwrap();
        assert!(!Arc::ptr_eq(&lost, &rejoined));
        assert_eq!(lost.native_instance(), rejoined.native_instance());
        assert!(Arc::ptr_eq(&first_channel, &first.connect().await.unwrap()));
        // Even if a project-level channel receives a host-wide invalidation,
        // that channel is not the prepared Desktop's own-Git signal relay.
        assert!(first.translate(&first_channel,svode_protocol::SignalNotification::Changed{
            address:RequestAddress::Host,
            name:"git-identity:global-changed".into(),
            evidence:Value::Null,
        }).await.is_none());
        assert_eq!(host_call(&routes,"first","set_git_identity",json!({
            "name":"Renamed Local", "email":"updated@example.invalid",
            "expectedFingerprint":updated["canonical"]["fingerprint"],
        })).await["status"],"updated");
        assert_eq!(tokio::time::timeout(Duration::from_secs(5),events.recv()).await.unwrap(),Some(json!({"name":"git-identity:global-changed","payload":null})));
        assert!(tokio::time::timeout(Duration::from_millis(250),events.recv()).await.is_err());
        assert!(routes.route_call("second","git_status",&json!({"spacePath":alias})).is_err());
        assert!(routes.route_call("second","git_auto_version",&json!({"spacePath":alias})).is_err());
        for (space, repo) in [(alias.clone(), alias.clone()), (alias.join("notes"), alias.clone()), (alias.join("independent"), alias.join("independent"))] {
            assert_eq!(call(&first,"git_auto_version",json!({"spacePath":space})).await["repository"],json!(repo));
        }
        assert_eq!(call(&first,"git_status",json!({"spacePath":alias.join("notes")})).await["repository"],json!(alias));
        let preview=call(&first,"get_project_fanout_preview",json!({"rootPath":alias})).await;
        assert_eq!(preview.as_array().unwrap().len(),1,"{preview:?}");
        assert_eq!(preview[0]["spacePath"],json!(alias.join("independent")));
        assert_eq!(preview[0]["currentEffective"]["email"],"updated@example.invalid");
        assert_eq!(preview[0]["source"],"partial");
        call(&first,"set_project_identity",json!({"rootPath":alias,"name":"Repo author","email":"repo@example.invalid","targetSpaces":[alias.join("independent")]})).await;
        assert_eq!(call(&same,"get_repo_identity",json!({"repoPath":first_path})).await["effective"]["email"],"repo@example.invalid");
        assert_eq!(call(&first,"get_repo_identity",json!({"repoPath":alias.join("independent")})).await["effective"]["name"],"Repo author");
        assert_eq!(call(&second,"get_repo_identity",json!({"repoPath":second_path})).await["effective"]["email"],"updated@example.invalid");
        call(&first,"set_repo_identity",json!({"repoPath":alias.join("independent"),"name":"Child override","email":"child@example.invalid"})).await;
        let child_identity=call(&same,"get_repo_identity",json!({"repoPath":child})).await;
        assert_eq!(child_identity["source"],"local");
        assert_eq!(child_identity["effective"]["email"],"child@example.invalid");
        call(&first,"set_repo_identity",json!({"repoPath":alias.join("independent"),"name":null,"email":null})).await;
        assert_eq!(call(&same,"get_repo_identity",json!({"repoPath":child})).await["effective"]["email"],"updated@example.invalid");

        let access=call(&first,"repository_access_activate",json!({"spacePath":alias})).await;
        assert_eq!(access["status"],"writable","{access:?}");
        let same_access=call(&same,"repository_access_get",json!({"spacePath":first_path})).await;
        assert_eq!(access["repositoryId"],same_access["repositoryId"]);
        assert_ne!(access["repositoryId"],call(&second,"repository_access_get",json!({"spacePath":second_path})).await["repositoryId"]);
        assert_eq!(call(&first,"git_get_remote",json!({"spacePath":alias})).await,json!(bare));

        let (send,mut transfer)=tokio::sync::mpsc::unbounded_channel();
        let sub=first.call("subscribe_git_transfer",json!({"projectPath":alias}),Some(svode_runtime::stream::Stream::new(move |frame| send.send(serde_json::from_str::<Value>(&frame).unwrap()).is_ok()))).await.unwrap();
        let snap=transfer.recv().await.unwrap();
        assert_eq!(snap["type"],"snapshot");
        assert_eq!(snap["position"],0);
        assert!(snap["items"].as_array().unwrap().is_empty());

        // External write from the host is visible to both windows and
        // explicit version creation uses the effective local override.
        fs::write(first_path.join("notes/Page.md"),"External content\n").unwrap();
        let status=call(&same,"git_status",json!({"spacePath":first_path})).await;
        assert!(status["files"].as_array().unwrap().iter().any(|file| file["path"]=="notes/Page.md"));
        let report=call(&first,"git_commit_paths",json!({"projectPath":alias,"spacePath":alias.join("notes"),"filePaths":["Page.md"]})).await;
        assert_eq!(report["repository"],json!(alias));
        assert_eq!(host_git(&home,&first_path,&["log","-1","--format=%an|%ae|%cn|%ce"]),"Repo author|repo@example.invalid|Repo author|repo@example.invalid");
        assert_eq!(host_git(&home,&first_path,&["show","HEAD:notes/Page.md"]),"External content");
        assert_eq!(host_git(&home,&second_path,&["rev-parse","HEAD"]),second_head);
        assert!(!call(&first,"git_unpushed_commits",json!({"spacePath":alias})).await.as_array().unwrap().is_empty());

        // Drive a real local Git push with a deterministic LFS-report
        // producer (synthetic progress, no network or credentials).
        svode_testkit::write_executable(&first_path.join(".git/hooks/pre-push"),"#!/bin/sh\ncat >/dev/null\nif [ -n \"$GIT_LFS_PROGRESS\" ]; then\n  printf 'upload 1/1 4/12 example.pdf\\n' > \"$GIT_LFS_PROGRESS\"\n  sleep 1\nfi\nexit 0\n").unwrap();
        let push=first.call("git_push",json!({"spacePath":alias}),None);
        let observe=async {
            let mut last=0;
            let mut progress=false;
            loop {
                let frame=transfer.recv().await.unwrap();
                let position=frame["position"].as_u64().unwrap();
                assert!(position>last);
                last=position;
                assert_eq!(frame["update"]["repository"],json!(alias));
                if frame["update"]["progress"].is_null() { assert!(progress); break; }
                assert_eq!(frame["update"]["progress"]["path"],"example.pdf");
                progress=true;
            }
        };
        let (push,())=tokio::join!(push,observe);
        assert!(push.is_ok(),"{push:?}");
        assert_eq!(host_git(&home,&bare,&["rev-parse",&branch]),host_git(&home,&first_path,&["rev-parse","HEAD"]));
        // A new connection can only observe the owner's snapshot. It cannot
        // replay the completed push or rewind this subscriber's position.
        first_channel.disconnect();
        let restored=tokio::time::timeout(Duration::from_secs(8),transfer.recv()).await.unwrap().unwrap();
        assert_eq!(restored["type"],"snapshot");
        assert!(restored["position"].as_u64().unwrap()>1);
        assert!(restored["items"].as_array().unwrap().is_empty());
        assert!(!Arc::ptr_eq(&first_channel,&first.connect().await.unwrap()));
        call(&first,"unsubscribe_git_transfer",json!({"projectPath":alias,"subscriptionId":sub})).await;
        assert!(first.state.lock().await.git_transfers.is_empty());

        // Local policy is stored on the host repository, resolves inline
        // Spaces to that owner, and remains independent for other copies.
        let policy=GitUserPolicy{auto_commit_content:true,..Default::default()};
        call(&first,"git_set_user_policy",json!({"spacePath":alias.join("notes"),"projectPath":alias,"policy":policy})).await;
        assert_eq!(call(&same,"git_get_user_policy",json!({"spacePath":first_path})).await["autoCommitContent"],true);
        assert_eq!(call(&second,"git_get_user_policy",json!({"spacePath":second_path})).await["autoCommitContent"],false);
        call(&first,"git_sync_trigger",json!({"spacePath":alias,"trigger":"focused"})).await;
        call(&first,"watch_space",json!({"space":alias.join("notes"),"watchFiles":true})).await;
        let page=call(&first,"read_page",json!({"space":alias.join("notes"),"path":"Page.md"})).await;
        let written=call(&first,"write_page_body",json!({"space":alias.join("notes"),"path":"Page.md","content":"Edited from client\n","sourceVersion":page["source_version"]})).await;
        assert!(written.is_object());
        call(&first,"git_close_version_groups",json!({"spacePaths":[alias.join("notes")],"left":"Page.md"})).await;
        call(&first,"git_close_version_groups",json!({"spacePaths":[alias,alias.join("notes"),alias.join("independent")],"left":null})).await;
        tokio::time::timeout(Duration::from_secs(8),async {
            loop {
                if host_git(&home,&first_path,&["show","HEAD:notes/Page.md"])=="Edited from client" { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.expect("owner closes the content version");
        assert_eq!(host_git(&home,&first_path,&["log","-1","--format=%ae|%ce"]),"repo@example.invalid|repo@example.invalid");
        assert_eq!(fs::read_to_string(second_path.join("notes/Page.md")).unwrap(),"Original two\n");
        // The SSH owner-device projection is a different caller of the same
        // physical project and runtime. Exercise its authenticated bridge
        // without an SSH network or changing the local Git config.
        let mut bridge=Command::new(&binary)
            .args(["stdio-bridge","--join-only"])
            .env("HOME",&home)
            .env("XDG_CONFIG_HOME",home.join("config"))
            .env("XDG_DATA_HOME",home.join("data"))
            .env("SVODE_PRODUCT_IDENTIFIER","svode-test")
            .env("GIT_CONFIG_GLOBAL",home.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM","1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn().unwrap();
        let mut output=tokio::io::BufReader::new(bridge.stdout.take().unwrap());
        svode_runtime::ssh_bridge::wait_for_ready(&mut output,Duration::from_secs(5)).await.unwrap();
        let paired=ChannelClient::connect_owner(
            tokio::io::join(output,bridge.stdin.take().unwrap()),
            svode_protocol::ClientHello{
                generations:svode_protocol::SUPPORTED_GENERATIONS,
                client_class:svode_protocol::ClientClass::Desktop,
                build:"git fixture".into(),
            },
            svode_core::runtime::identity::DeviceIdentity{id:uuid::Uuid::new_v4(),name:"Paired fixture".into()},
            Some(first.machine_id()),
        ).await.unwrap();
        paired.confirm_owner_profile(&svode_core::runtime::identity::ParticipantProfile{
            name:"Paired author".into(),email:"paired@example.invalid".into(),
        }).await.unwrap();
        assert_eq!(paired.hello().instance_id,first_channel.hello().instance_id);
        let (key,_admitted)=routes.prepare_authenticated_copy(first.address.clone(),paired,Arc::new(||panic!("fixture channel unexpectedly reconnected")));
        let paired_route=routes.project_copy(&key).unwrap();
        paired_route.connect().await.unwrap();
        routes.bind("paired",paired_route.clone());
        let availability=routes.try_host_settings("paired","git_check_availability",&json!({}),paired_route.copy_session(),&package()).await.unwrap().unwrap();
        assert_eq!(availability["git"],true);
        assert_eq!(routes.try_host_settings("paired","git_agent_rules",&json!({}),paired_route.copy_session(),&package()).await.unwrap().unwrap(),host_call(&routes,"home","git_agent_rules",json!({})).await);
        assert!(matches!(routes.try_host_settings("paired","get_git_identity",&json!({}),paired_route.copy_session(),&package()).await,Err(RuntimeError::CapabilityUnavailable)));
        assert!(matches!(paired_route.call("get_repo_identity",json!({"repoPath":key}),None).await,Err(RuntimeError::CapabilityUnavailable)));
        assert_eq!(host_call(&routes,"paired","get_git_identity",json!({})).await["global"]["email"],"updated@example.invalid");
        call(&first,"git_set_user_policy",json!({"spacePath":alias,"policy":GitUserPolicy::default()})).await;
        let original_config=fs::read(first_path.join(".git/config")).unwrap();
        fs::write(first_path.join("Paired.md"),"Paired edit\n").unwrap();
        call(&paired_route,"git_commit_paths",json!({"spacePath":key,"filePaths":["Paired.md"]})).await;
        assert_eq!(host_git(&home,&first_path,&["log","-1","--format=%ae|%ce"]),"paired@example.invalid|runtime@svode.invalid");
        assert_eq!(fs::read(first_path.join(".git/config")).unwrap(),original_config);
        assert_eq!(call(&first,"get_repo_identity",json!({"repoPath":alias})).await["effective"]["email"],"repo@example.invalid");

        // The ticket/receipt uses the selected host and original repository,
        // not credentials or Git config of the rendering process.
        let https="https://fixture.invalid/local-parity.git";
        host_git(&home,&first_path,&["remote","set-url","origin",https]);
        let plan=call(&first,"git_credential_plan_repository",json!({"spacePath":alias,"remoteUrl":https})).await;
        assert_eq!(plan["authMethod"],"https");
        let save=json!({"spacePath":alias,"remoteUrl":https,"planId":plan["planId"],"username":"synthetic-local","password":"synthetic-token"});
        assert!(same.call("git_credential_save_repository",json!({"spacePath":first_path,"remoteUrl":https,"planId":plan["planId"],"username":"synthetic-local","password":"synthetic-token"}),None).await.is_err());
        assert!(!home.join(".git-credentials").exists());
        call(&first,"git_credential_save_repository",save).await;
        assert_eq!(call(&first,"git_credential_check_repository",json!({"spacePath":alias,"remoteUrl":https,"planId":plan["planId"]})).await,"saved");
        assert!(home.join(".git-credentials").is_file());
        // The same selected repository can authenticate on the paired
        // execution owner, but its receipt belongs to that exact channel.
        let paired_url="https://fixture.invalid/paired-parity.git";
        host_git(&home,&first_path,&["remote","set-url","origin",paired_url]);
        let before=fs::read(home.join(".git-credentials")).unwrap();
        let paired_plan=call(&paired_route,"git_credential_plan_repository",json!({"spacePath":key,"remoteUrl":paired_url})).await;
        assert_eq!(paired_plan["authMethod"],"https");
        let paired_save=json!({"spacePath":key,"remoteUrl":paired_url,"planId":paired_plan["planId"],"username":"synthetic-paired","password":"synthetic-paired-token"});
        assert!(first.call("git_credential_save_repository",json!({"spacePath":alias,"remoteUrl":paired_url,"planId":paired_plan["planId"],"username":"synthetic-paired","password":"synthetic-paired-token"}),None).await.is_err());
        assert_eq!(fs::read(home.join(".git-credentials")).unwrap(),before);
        call(&paired_route,"git_credential_save_repository",paired_save).await;
        assert_eq!(call(&paired_route,"git_credential_check_repository",json!({"spacePath":key,"remoteUrl":paired_url,"planId":paired_plan["planId"]})).await,"saved");
        assert_ne!(fs::read(home.join(".git-credentials")).unwrap(),before);
        paired_route.close();
        let _=bridge.kill().await;
        assert_eq!(host_git(&home,&second_path,&["rev-parse","HEAD"]),second_head);
        routes.detach_local_home().await;
        assert!(matches!(routes.try_host_settings("home","set_git_identity",&change,None,&package()).await,Err(RuntimeError::RuntimeUnavailable)));
        drop(observer);
        server.kill().await.unwrap();
    }).await.expect("prepared Git owner process fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_machine_status_profile_and_stop_target_the_same_installation_and_instance() {
    use crate::ssh::machines::{
        ensure_client_device, prepared_local_status, prepared_local_stop, read_client_device,
    };
    use svode_client::recovery::ConnectionPhase;
    use svode_runtime::lifecycle::StopOutcome;
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(45), async {
        let fixture = tempfile::Builder::new().prefix("sv-machine-").tempdir_in("/tmp").unwrap();
        let home = fixture.path().canonicalize().unwrap().join("home");
        #[cfg(target_os = "macos")]
        let config = home.join("Library/Application Support/svode-test");
        #[cfg(target_os = "linux")]
        let config = home.join("config/svode-test");
        fs::create_dir_all(&config).unwrap();
        let config_file = config.join("runtime-identity.json");
        fs::write(home.join(".gitconfig"), "[user]\nname = Machine Fixture\nemail = machine@example.invalid\n").unwrap();
        let routes = RemoteRoutes::client_only(config.clone());
        let stopped = prepared_local_status(&routes).await;
        assert_eq!(stopped.phase, ConnectionPhase::RuntimeStopped);
        assert!(stopped.local_client && !stopped.connected);
        assert!(stopped.version.is_none() && stopped.lifecycle.is_none());
        assert!(stopped.installation.is_none(), "isolated control does not inspect the installed account");
        assert!(routes.local_git_profile_proposal().await.is_err());
        assert!(read_client_device(&config).is_err());
        assert!(!config_file.exists(), "passive reads cannot initialize an owner");
        let error = prepared_local_stop(&routes, uuid::Uuid::new_v4(), "stale".into()).await.unwrap_err();
        assert_eq!(serde_json::to_value(error).unwrap()["code"], "SSH_RUNTIME_STOPPED");
        // Adding a remote machine on the very first launch needs the same
        // durable device identity, but cannot depend on a running local host.
        let cold_device = ensure_client_device(&config).unwrap();
        let cold_bytes = fs::read(&config_file).unwrap();
        assert_eq!(read_client_device(&config).unwrap().id, cold_device.id);
        assert_eq!(prepared_local_status(&routes).await.phase, ConnectionPhase::RuntimeStopped);
        assert!(routes.join_local_channel().await.unwrap().is_none());
        let spawn = || async {
            ensure_server_profile(&config);
            let startup = svode_runtime::local::lock_startup(&config).await.unwrap();
            fs::write(startup.directory().join("demand.json"),serde_json::to_vec(&json!({
                "paths": [],
                "guarantees": Guarantees {
                    mode: RuntimeMode::OnDemand, supervisor: Supervisor::Detached,
                    last_logout: LoginSurvival::Unknown, boot_start: BootStart::NotStarted,
                    condition: HostCondition::NoUserManager, action: OwnerAction::ConfigureSupervisor,
                }
            })).unwrap()).unwrap();
            drop(startup);
            Command::new(&binary)
                .arg("--serve-on-demand")
                .env("HOME",&home)
                .env("XDG_CONFIG_HOME",home.join("config"))
                .env("XDG_DATA_HOME",home.join("data"))
                .env("SVODE_PRODUCT_IDENTIFIER","svode-test")
                .env("GIT_CONFIG_GLOBAL",home.join(".gitconfig"))
                .env("GIT_CONFIG_NOSYSTEM","1")
                .stdout(Stdio::null()).kill_on_drop(true).spawn().unwrap()
        };
        let wait_for_channel = || async {
            tokio::time::timeout(Duration::from_secs(10),async {
                loop {
                    if let Ok(Some(channel)) = routes.join_local_channel().await { break channel; }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await.unwrap()
        };
        let mut server = spawn().await;
        let observer = wait_for_channel().await;
        let machine = observer.hello().machine.clone();
        let instance = observer.hello().instance_id;
        let device_file = fs::read(&config_file).unwrap();
        let device = read_client_device(&config).unwrap();
        assert_eq!(device.id, cold_device.id);
        assert_eq!(device_file, cold_bytes);
        assert_eq!(device.id, observer.hello().caller.device_id);
        assert_eq!(device.name, machine.name);
        assert_eq!(fs::read(&config_file).unwrap(), device_file);
        let available = prepared_local_status(&routes).await;
        assert_eq!(available.phase, ConnectionPhase::Connected);
        assert!(!available.connected, "an observation is not a retained client");
        assert_eq!(available.version.as_deref(), Some(observer.hello().build.as_str()));
        assert_eq!(available.compatibility, Some(true));
        assert!(available.installation.is_none());
        let status = available.lifecycle.unwrap();
        assert_eq!(status.instance_id, instance);
        assert_eq!(available.guarantees, Some(status.guarantees));
        let proposal = routes.local_git_profile_proposal().await.unwrap().unwrap();
        assert_eq!(proposal.email, "machine@example.invalid");
        assert_eq!(proposal.name, "Machine Fixture");
        assert!(routes.retained_local_home().await.is_none());
        routes.retain_local_home(local::LocalHostIntent::JoinOnly, &crate::mcp::active::ActiveProjectState::new(), |_| {}).await.unwrap();
        assert!(prepared_local_status(&routes).await.connected);
        routes.detach_local_home().await;
        let detached = prepared_local_status(&routes).await;
        assert!(!detached.connected);
        assert_eq!(detached.lifecycle.as_ref().unwrap().instance_id, instance);
        assert!(server.try_wait().unwrap().is_none());
        let confirmation = detached.lifecycle.unwrap().confirmation;
        assert_eq!(prepared_local_stop(&routes, instance, confirmation.clone()).await.unwrap(), StopOutcome::Stopping);
        assert!(tokio::time::timeout(Duration::from_secs(8),server.wait()).await.unwrap().unwrap().success());
        drop(observer);
        assert_eq!(prepared_local_status(&routes).await.phase, ConnectionPhase::RuntimeStopped);
        assert!(routes.local_git_profile_proposal().await.is_err(), "offline proposal must not read renderer Git config");
        assert_eq!(read_client_device(&config).unwrap().id, device.id);
        assert_eq!(fs::read(&config_file).unwrap(), device_file);
        assert!(routes.join_local_channel().await.unwrap().is_none());
        // Explicitly launch a new host fixture, then attempt the stale UI
        // confirmation. It cannot stop or present a new confirmation for B.
        let mut next = spawn().await;
        let next_observer = wait_for_channel().await;
        let next_instance = next_observer.hello().instance_id;
        assert_ne!(next_instance, instance);
        assert_eq!(next_observer.hello().machine, machine);
        let error = prepared_local_stop(&routes, instance, confirmation).await.unwrap_err();
        assert_eq!(serde_json::to_value(error).unwrap()["code"], "SSH_RUNTIME_CHANGED");
        let report = prepared_local_status(&routes).await;
        assert_eq!(report.phase, ConnectionPhase::Connected);
        let next_status = report.lifecycle.unwrap();
        assert_eq!(next_status.instance_id, next_instance);
        assert!(!next_status.stopping);
        // A mismatched durable local identity cannot grant machine status
        // or dispatch Stop to a peer with the same endpoint. Restore only
        // this fixture's original bytes after the refusal.
        let mut other: Value = serde_json::from_slice(&device_file).unwrap();
        other["machineId"] = json!(uuid::Uuid::new_v4());
        fs::write(&config_file, serde_json::to_vec(&other).unwrap()).unwrap();
        let rejected = prepared_local_status(&routes).await;
        assert_eq!(rejected.phase, ConnectionPhase::Rejected);
        assert!(rejected.version.is_none() && rejected.lifecycle.is_none() && !rejected.connected);
        assert!(rejected.installation.is_none());
        let error = prepared_local_stop(&routes, next_instance, next_status.confirmation.clone()).await.unwrap_err();
        assert_eq!(serde_json::to_value(error).unwrap()["code"], "SSH_MACHINE_CHANGED");
        fs::write(&config_file, &device_file).unwrap();
        assert!(!prepared_local_status(&routes).await.lifecycle.unwrap().stopping);
        // The menu stops the server from another process. A live Desktop
        // loses its retained Home and may rejoin, but cannot start a server.
        routes.retain_local_home(local::LocalHostIntent::JoinOnly, &crate::mcp::active::ActiveProjectState::new(), |_| {}).await.unwrap();
        assert!(prepared_local_status(&routes).await.connected);
        assert_eq!(svode_runtime::local::control::request_stop(&next_observer, Some(next_status.confirmation)).await.unwrap(), StopOutcome::Stopping);
        assert!(tokio::time::timeout(Duration::from_secs(8),next.wait()).await.unwrap().unwrap().success());
        drop(next_observer);
        tokio::time::timeout(Duration::from_secs(3), async {
            while routes.retained_local_home().await.is_some() {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert_eq!(prepared_local_status(&routes).await.phase, ConnectionPhase::RuntimeStopped);
        assert!(routes.join_local_channel().await.unwrap().is_none());
    }).await.expect("prepared local machine fixture");
}
