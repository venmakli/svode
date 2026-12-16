use super::*;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use svode_core::storage::config::BinaryRoutingConfig;
use svode_core::variables::DeviceSecretStore;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};
use svode_testkit::s3::S3Stand;

fn package() -> tauri::PackageInfo {
    tauri::PackageInfo {
        name: "fixture".into(),
        version: env!("CARGO_PKG_VERSION").parse().unwrap(),
        authors: "",
        description: "",
        crate_name: "",
    }
}

// An independent host-side Git process, using only the fixture repository
// and the sidecar wiring persisted there by the server. No Desktop owner.
fn host_git(project: &Path, home: &Path, args: &[&str], input: &[u8]) -> std::process::Output {
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(project)
        .args(args)
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn git_ok(project: &Path, home: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    let result = host_git(project, home, args, input);
    assert!(
        result.status.success(),
        "fixture Git action {:?} failed: {}",
        args,
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

async fn project_call(routes: &RemoteRoutes, label: &str, operation: &str, params: Value) -> Value {
    let route = routes
        .route_call(label, operation, &params)
        .unwrap()
        .unwrap();
    route.call(operation, params, None).await.unwrap()
}

async fn host_variables(
    routes: &RemoteRoutes,
    label: &str,
    operation: &str,
    params: Value,
) -> Value {
    routes
        .try_prepared_host_variables(label, operation, &params, None, &package())
        .await
        .unwrap()
        .unwrap()
}

fn owner_revision(catalog: &Value, owner: &Value) -> Value {
    catalog["owners"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["owner"] == *owner)
        .unwrap()["revision"]
        .clone()
}

fn variable_entry<'a>(catalog: &'a Value, name: &str) -> &'a Value {
    catalog["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_variables_storage_and_lfs_share_the_exact_host() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(100), async {
        let fixture = tempfile::Builder::new().prefix("sv-store-").tempdir_in("/tmp").unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let home = root.join("home");
        #[cfg(target_os = "macos")]
        let config = home.join("Library/Application Support/svode-test");
        #[cfg(target_os = "linux")]
        let config = home.join("config/svode-test");
        fs::create_dir_all(&config).unwrap();
        fs::write(home.join(".gitconfig"), "[user]\n  name = Storage Fixture\n  email = fixture@example.invalid\n").unwrap();
        let project = root.join("first");
        let other = root.join("second");
        let make = |path: &Path| {
            scaffold::scaffold(path, "Same project", "", "", scaffold::Storage::Own).unwrap();
            let notes = path.join("notes");
            scaffold::scaffold(&notes, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
            let child = scaffold::connect_child(path, "notes", "Notes", "", None).unwrap().id;
            fs::write(notes.join("source.md"), b"unchanged original bytes\n").unwrap();
            fs::write(path.join("app.yaml"), b"runtime:\n  type: process\n  start:\n    argv: [fixture]\n  url: http://127.0.0.1:3210\nenvironment:\n  TOKEN: ${TOKEN}\n").unwrap();
            git_ok(path, &home, &["init", "-q"], b"");
            git_ok(path, &home, &["add", "."], b"");
            git_ok(path, &home, &["commit", "-qm", "Fixture"], b"");
            child
        };
        let child = make(&project);
        let other_child = make(&other);
        registry::add(&config, "copy-one", project.to_str().unwrap()).unwrap();
        registry::add(&config, "copy-two", other.to_str().unwrap()).unwrap();
        let unchanged = fs::read(other.join(".svode/config.json")).unwrap();
        let store = DeviceSecretStore::new(&config);
        store.use_file().unwrap();

        let routes = RemoteRoutes::client_only(config.clone());
        let global = json!({"scope":"global"});
        assert!(matches!(routes.try_prepared_host_variables("home", "get_secret_store", &json!({}), None, &package()).await, Err(RuntimeError::RuntimeUnavailable)));
        ensure_protected_anchor(&config);
        let startup = svode_runtime::local::lock_startup(&config).await.unwrap();
        fs::write(startup.directory().join("demand.json"), serde_json::to_vec(&json!({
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
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
            .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn().unwrap();
        let observer = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(host) = routes.local_host(local::LocalHostIntent::JoinOnly).await { break host; }
                assert!(server.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.unwrap();

        let empty = host_variables(&routes, "home", "get_app_variables", json!({"scope":null})).await;
        let create = |name: &str, value: &str, revision: Value| json!({"input":{
            "source":{"owner":global,"name":name},"kind":"secret","mode":"local",
            "operation":"create","value":value,"revision":revision,
        }});
        let denied = create("ACCESS", "synthetic-access", owner_revision(&empty, &global));
        assert!(matches!(routes.try_prepared_host_variables("home", "upsert_app_variable", &denied, None, &package()).await, Err(RuntimeError::RuntimeUnavailable)));
        assert!(host_variables(&routes, "home", "get_app_variables", json!({})).await["entries"].as_array().unwrap().is_empty());

        let signals = crate::runtime::RuntimeSignals::default();
        let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
        signals.subscribe_for_test("home", SignalScope::ExecutionHost, move |body| {
            let value = body.deserialize::<Value>().unwrap();
            if value["name"] == "app-settings:variables-changed" { let _ = send.send(value); }
            Ok(())
        });
        routes.retain_local_home(local::LocalHostIntent::JoinOnly, &crate::mcp::active::ActiveProjectState::new(), signals.home_catalogue_delivery()).await.unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap(), Some(json!({"name":"app-settings:variables-changed","payload":null})));

        let secret_location = host_variables(&routes, "home", "get_secret_store", json!({})).await;
        assert_eq!(secret_location["kind"], "file");
        assert!(secret_location["file"].as_str().unwrap().ends_with("secrets.json"));
        // A selected external window cannot receive the local Global request.
        let foreign_key = routes.prepare_copy(ProjectAddress {
            machine_id: uuid::Uuid::new_v4(), project_id: "copy-one".into(),
        }, Arc::new(|| panic!("unqualified local Variables must not connect an external copy")));
        let foreign = routes.project_copy(&foreign_key).unwrap();
        routes.bind("external", foreign.clone());
        assert_eq!(host_variables(&routes, "external", "get_secret_store", json!({})).await, secret_location);
        assert!(matches!(routes.try_prepared_host_variables("external", "get_secret_store", &json!({}), Some(foreign.copy_session().unwrap() + 1), &package()).await, Err(RuntimeError::RuntimeRestarted)));

        let access = "synthetic-access";
        let secret = "synthetic-secret";
        for (name, value) in [("ACCESS", access), ("SECRET", secret)] {
            let catalog = host_variables(&routes, "home", "get_app_variables", json!({})).await;
            let result = host_variables(&routes, "home", "upsert_app_variable", create(name, value, owner_revision(&catalog, &global))).await;
            assert_eq!(result["effects"], json!([]));
            assert_eq!(tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap(), Some(json!({"name":"app-settings:variables-changed","payload":null})));
        }

        let first = routes.open_local_project("first", routes.local_host(local::LocalHostIntent::JoinOnly).await.unwrap(), project.clone()).await.unwrap();
        let second = routes.open_local_project("second", routes.local_host(local::LocalHostIntent::JoinOnly).await.unwrap(), other.clone()).await.unwrap();
        assert_eq!(first.address.project_id, "copy-one");
        assert_eq!(second.address.project_id, "copy-two");
        assert_eq!(first.connect().await.unwrap().hello().instance_id, second.connect().await.unwrap().hello().instance_id);
        first.set_interest(SignalScope::Project { project: first.root_key() }, true).await.unwrap();
        first.set_interest(SignalScope::Space { project: first.root_key(), space: first.root_key() }, true).await.unwrap();
        first.set_interest(SignalScope::ExecutionHost, true).await.unwrap();
        let first_channel = first.connect().await.unwrap();
        let root_scope = json!({"projectPath":project,"spaceId":null});
        let child_scope = json!({"projectPath":project,"spaceId":child});
        let other_scope = json!({"projectPath":other,"spaceId":other_child});
        let scoped = |scope: &Value| json!({"scope":scope,"includeGlobal":true});
        assert!(routes.route_call("second", "get_app_variables", &scoped(&child_scope)).is_err());
        assert!(routes.route_call("second", "get_assets_config", &child_scope).is_err());
        assert!(routes.try_prepared_host_variables("first", "get_app_variables", &scoped(&child_scope), None, &package()).await.unwrap().is_none());

        let project_owner = json!({"scope":"project"});
        let space_owner = json!({"scope":"space","id":child});
        for (scope, owner, name, mode, value) in [
            (&root_scope, &project_owner, "PORTABLE", "git", "portable-fixture"),
            (&child_scope, &space_owner, "LOCAL", "local", "local-fixture"),
        ] {
            let catalog = project_call(&routes, "first", "get_app_variables", scoped(scope)).await;
            assert_eq!(catalog["defaultOwner"], *owner);
            let result = project_call(&routes, "first", "upsert_app_variable", json!({"input":{
                "scope":scope,"source":{"owner":owner,"name":name},"kind":"variable",
                "mode":mode,"operation":"create","value":value,"revision":owner_revision(&catalog, owner)
            }})).await;
            if mode == "local" {
                assert_eq!(result["effects"], json!([]));
            } else {
                assert_eq!(result["effects"].as_array().unwrap().len(), 1);
            }
        }
        let catalog = project_call(&routes, "first", "get_app_variables", scoped(&child_scope)).await;
        assert_eq!(variable_entry(&catalog, "LOCAL")["value"], "local-fixture");
        assert_eq!(variable_entry(&catalog, "PORTABLE")["value"], "portable-fixture");
        for name in ["ACCESS", "SECRET"] {
            let entry = variable_entry(&catalog, name);
            assert_eq!(entry["hasValue"], true);
            assert!(entry.get("value").is_none());
        }
        assert!(!catalog.to_string().contains(access) && !catalog.to_string().contains(secret));
        let isolated = project_call(&routes, "second", "get_app_variables", scoped(&other_scope)).await;
        assert!(!isolated.to_string().contains("PORTABLE") && !isolated.to_string().contains("LOCAL"));
        assert!(fs::read_to_string(project.join(".svode/config.json")).unwrap().contains("portable-fixture"));
        assert!(!fs::read_to_string(project.join("notes/.svode/config.json")).unwrap().contains("local-fixture"));
        assert!(fs::read_to_string(project.join("notes/.svode/local.json")).unwrap().contains("local-fixture"));

        let context = json!({"projectPath":project,"spaceId":null,"ownerPath":"."});
        let contextual = project_call(&routes, "first", "get_app_variables", json!({"context":context})).await;
        project_call(&routes, "first", "set_app_variable_binding", json!({"input":{
            "context":context,"referenceName":"TOKEN","source":{"owner":global,"name":"SECRET"},
            "revision":contextual["bindingRevision"]
        }})).await;
        let contextual = project_call(&routes, "first", "get_app_variables", json!({"context":context})).await;
        assert!(contextual["context"].as_array().unwrap().iter().any(|entry| entry["referenceName"] == "TOKEN" && entry["resolved"] == true && entry["explicit"] == true));
        assert!(!contextual.to_string().contains(secret));

        let inherited = project_call(&routes, "first", "get_assets_config", child_scope.clone()).await;
        assert_eq!(inherited["strategy"], "local");
        assert_eq!(inherited["inheritedFromProject"], true);
        assert!(project_call(&routes, "first", "list_assets", root_scope.clone()).await.is_array());
        assert!(project_call(&routes, "first", "count_local_files", root_scope.clone()).await.is_number());
        let stand = S3Stand::start(access);
        let s3 = json!({"endpoint":stand.endpoint,"bucket":"assets","region":"us-east-1","prefix":"project/root"});
        let bindings = json!({"accessKey":{"owner":global,"name":"ACCESS"},"secretKey":{"owner":global,"name":"SECRET"}});
        assert_eq!(project_call(&routes, "first", "check_s3_bindings", json!({"projectPath":project,"spaceId":null,"target":s3,"bindings":bindings})).await, true);
        assert!(stand.keys().is_empty());
        project_call(&routes, "first", "set_assets_strategy", json!({
            "projectPath":project,"spaceId":null,"strategy":"lfs-s3",
            "binaryRouting":BinaryRoutingConfig::new_project_default(),"s3Config":s3,"s3Bindings":bindings
        })).await;
        let agent_bytes = fs::read_to_string(project.join(".svode/lfs-s3-agent.json")).unwrap();
        assert!(!agent_bytes.contains(access) && !agent_bytes.contains(secret));
        let agent_config: svode_core::storage::s3::AgentConfig = serde_json::from_str(&agent_bytes).unwrap();
        assert_eq!(agent_config.project_path, project);
        assert_eq!(agent_config.global_directory, config);
        assert_eq!(agent_config.space_id, None);
        let effective = project_call(&routes, "first", "get_assets_config", child_scope.clone()).await;
        assert_eq!(effective["strategy"], "lfs-s3");
        assert_eq!(effective["inheritedFromProject"], true);
        let saved = project_call(&routes, "first", "get_s3_bindings", child_scope.clone()).await;
        assert_eq!(saved["bindings"], bindings);
        assert_eq!(saved["ready"], true);
        assert!(!saved.to_string().contains(secret));
        assert_eq!(project_call(&routes, "first", "has_s3_credentials", root_scope.clone()).await, true);
        assert_eq!(project_call(&routes, "first", "diagnose_lfs_policy", root_scope.clone()).await["managedPolicyCurrent"], true);
        assert_eq!(project_call(&routes, "first", "diagnose_lfs_remote", root_scope.clone()).await["state"], "n/a");
        let status = project_call(&routes, "first", "get_lfs_status", root_scope.clone()).await;
        assert_eq!(status["gitLfsAvailable"], true);
        assert_eq!(status["state"], "ready");
        assert_eq!(project_call(&routes, "first", "repair_lfs", root_scope.clone()).await, "ready");
        let queue = project.join(".git/svode/lfs-unsent.json");
        fs::create_dir_all(queue.parent().unwrap()).unwrap();
        fs::write(&queue, json!({"remote":"origin","objects":[{"oid":"ab".repeat(32),"path":"Queued.png","size":321}],"stop":{"kind":"unreachable"}}).to_string()).unwrap();
        assert_eq!(project_call(&routes, "first", "get_lfs_status", root_scope.clone()).await["unsent"]["files"][0]["path"], "Queued.png");
        project_call(&routes, "first", "refresh_lfs_unsent", json!({"projectPath":project})).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(signal) = first.translate(&first_channel, first_channel.next_signal().await.unwrap()).await {
                    assert_ne!(signal["name"], "app-settings:variables-changed", "local project must rely on the retained host for Variables");
                    if signal["name"] == "space:lfs_state_changed" && signal["payload"]["unsent"]["files"][0]["path"] == "Queued.png" {
                        assert_eq!(signal["payload"]["projectPath"], json!(project));
                        assert!(signal["payload"]["spaceId"].is_null());
                        break;
                    }
                }
            }
        }).await.unwrap();
        project_call(&routes, "first", "watch_space", json!({"space":project,"watchFiles":true})).await;
        fs::create_dir_all(project.join(".assets")).unwrap();
        fs::write(project.join(".assets/source.png"), b"fixture asset").unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(signal) = first.translate(&first_channel, first_channel.next_signal().await.unwrap()).await
                    && signal["name"] == "space:assets_changed" {
                    assert_eq!(signal["payload"], json!({"projectPath":project,"space":project}));
                    break;
                }
            }
        }).await.unwrap();
        assert_eq!(fs::read(project.join(".assets/source.png")).unwrap(), b"fixture asset");

        // Actual Git LFS transfer using the sidecar chosen by the host.
        // A loopback fixture is the only service receiving synthetic bytes.
        let remote = root.join("bare");
        git_ok(&root, &home, &["init","--bare",remote.to_str().unwrap()], b"");
        git_ok(&project, &home, &["remote","add","origin",remote.to_str().unwrap()], b"");
        git_ok(&project, &home, &["config","lfs.locksverify","false"], b"");
        let bytes = b"synthetic source blob\0with original bytes\n";
        let oid = format!("{:x}", Sha256::digest(bytes));
        let pointer = git_ok(&project, &home, &["lfs","clean"], bytes);
        git_ok(&project, &home, &["lfs","push","--object-id","origin",&oid], b"");
        let key = format!("/assets/project/root/{}/{}/{}", &oid[..2], &oid[2..4], oid);
        assert_eq!(stand.get(&key).as_deref(), Some(bytes.as_slice()));
        let cache = format!("lfs.storage={}", root.join("download-cache").display());
        assert_eq!(git_ok(&project, &home, &["-c",&cache,"lfs","smudge"], &pointer), bytes);

        // Local store failure has typed, redacted readback and LFS transfer
        // failure. Restoring the exact existing store recovers without replay.
        fs::set_permissions(store.file(), fs::Permissions::from_mode(0o644)).unwrap();
        let unavailable = host_variables(&routes, "home", "get_app_variables", json!({})).await;
        assert_eq!(unavailable["owners"][0]["problem"]["code"], "secret_file_unsafe");
        assert!(!unavailable.to_string().contains(access) && !unavailable.to_string().contains(secret));
        let unavailable = first.call("has_s3_credentials", root_scope.clone(), None).await;
        assert!(matches!(unavailable, Err(RuntimeError::Operation { code, evidence }) if code == "storage" && !evidence.to_string().contains(secret) && !evidence.to_string().contains(access)));
        let bindings_unavailable = project_call(&routes, "first", "get_s3_bindings", root_scope.clone()).await;
        assert_eq!(bindings_unavailable["ready"], false);
        assert!(!bindings_unavailable.to_string().contains(secret) && !bindings_unavailable.to_string().contains(access));
        assert_eq!(project_call(&routes, "first", "get_lfs_status", root_scope.clone()).await["state"], "missing-creds");
        let fail_cache = format!("lfs.storage={}", root.join("fail-cache").display());
        let failed = host_git(&project, &home, &["-c",&fail_cache,"lfs","smudge"], &pointer);
        assert!(!failed.status.success());
        assert!(!String::from_utf8_lossy(&failed.stderr).contains(secret));
        fs::set_permissions(store.file(), fs::Permissions::from_mode(0o600)).unwrap();
        let recovered = host_variables(&routes, "home", "get_app_variables", json!({})).await;
        assert!(recovered["owners"][0]["problem"].is_null());
        assert_eq!(project_call(&routes, "first", "get_lfs_status", root_scope.clone()).await["state"], "ready");
        assert_eq!(git_ok(&project, &home, &["-c",&fail_cache,"lfs","smudge"], &pointer), bytes);

        let catalog = project_call(&routes, "first", "get_app_variables", scoped(&child_scope)).await;
        let entry = variable_entry(&catalog, "LOCAL");
        project_call(&routes, "first", "remove_app_variable", json!({"input":{
            "scope":child_scope, "source":entry["source"], "revision":entry["revision"]
        }})).await;
        assert_eq!(project_call(&routes, "first", "recover_app_variables", json!({"scope":child_scope,"source":space_owner})).await["completed"], false);
        assert_eq!(host_variables(&routes, "home", "recover_app_variables", json!({"source":global})).await["completed"], false);
        let catalog = host_variables(&routes, "home", "get_app_variables", json!({})).await;
        let entry = variable_entry(&catalog, "SECRET");
        host_variables(&routes, "home", "remove_app_variable", json!({"input":{
            "source":entry["source"], "revision":entry["revision"]
        }})).await;
        let catalog = host_variables(&routes, "home", "get_app_variables", json!({})).await;
        assert!(!catalog["entries"].as_array().unwrap().iter().any(|entry| entry["name"] == "SECRET"));
        assert_eq!(project_call(&routes, "second", "get_assets_config", other_scope).await["strategy"], "local");
        assert_eq!(fs::read(other.join(".svode/config.json")).unwrap(), unchanged);
        assert!(!other.join(".svode/lfs-s3-agent.json").exists());
        for root in [&project,&other] {
            assert_eq!(fs::read(root.join("notes/source.md")).unwrap(), b"unchanged original bytes\n");
        }

        routes.detach_local_home().await;
        drop(observer);
        server.kill().await.unwrap();
    }).await.unwrap();
}
