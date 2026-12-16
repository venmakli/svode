//! Actual OS-local server process with synthetic provider executables. Never
//! starts a user-installed provider or accesses the user's credential store.
use super::*;
use svode_agents::registry::AdapterRuntimeRegistry;
use svode_core::agent_adapters::AgentAdapterKind;
use svode_runtime::channel::PositionedItem;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};
use svode_runtime::stream::Stream;
use svode_runtime::terminal::local_sign_in;

fn package() -> tauri::PackageInfo {
    tauri::PackageInfo {
        name: "device agents fixture".into(),
        version: env!("CARGO_PKG_VERSION").parse().unwrap(),
        authors: "",
        description: "",
        crate_name: "",
    }
}

async fn host_call(routes: &RemoteRoutes, operation: &str, params: Value) -> Value {
    routes
        .try_prepared_host_device_agents("home", operation, &params, None, &package())
        .await
        .unwrap()
        .unwrap()
}

fn install_synthetic_mcp_artifacts(home: &Path) {
    let bundle = home.join("fixture-bundle");
    let payload = bundle.join("payload");
    fs::create_dir_all(&bundle).unwrap();
    for name in svode_install::RUNTIME_BINARIES {
        let script = if name == "svode-mcp" {
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"--bridge-protocol\" ]; then echo '{}'; exit 0; fi\necho '{name} 0.0.11'\n",
                svode_runtime::mcp::agent::protocol()
            )
        } else {
            format!("#!/bin/sh\necho '{name} 0.0.11'\n")
        };
        svode_testkit::write_executable(&bundle.join(name), script).unwrap();
    }
    fs::create_dir_all(payload.join(".claude-plugin")).unwrap();
    fs::create_dir_all(payload.join("skills/svode")).unwrap();
    fs::write(
        payload.join(".claude-plugin/plugin.json"),
        r#"{"name":"svode","version":"0.0.11"}"#,
    )
    .unwrap();
    fs::write(
        payload.join("skills/svode/SKILL.md"),
        "---\nname: svode\n---\n",
    )
    .unwrap();
    let runtime = svode_install::DesktopRuntime {
        binaries: &bundle,
        payload: &payload,
        version: "0.0.11",
    };
    svode_install::prepare_immutable_desktop_ownership(
        &svode_install::Layout::at(home.join(".svode")),
        &runtime,
        &runtime.immutable_image_sha256().unwrap(),
    )
    .unwrap();
}

async fn check_startup_repair(
    routes: &RemoteRoutes,
    host: Arc<local::LocalHostRoute>,
    home: &Path,
    runtime_config: &Path,
) {
    let config = home.join(".codex/config.toml");
    let skill = home.join(".agents/skills/svode");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "# keep\n[mcp_servers.svode]\ncommand = \"old\"\n[mcp_servers.svode.env]\nSVODE_MCP_MANAGED = \"svode-desktop-bridge-v1\"\n").unwrap();
    assert!(!skill.is_symlink());

    // Retire the initially admitted stream before its startup action. A
    // replacement stream to the same process must not inherit that action.
    let replaced = RemoteRoutes::client_only(runtime_config.to_owned());
    let active = crate::mcp::active::ActiveProjectState::new();
    let launch = replaced.begin_local_home_startup().unwrap();
    let initial = replaced
        .retain_local_home(local::LocalHostIntent::JoinOnly, &active, |_| {})
        .await
        .unwrap();
    replaced.detach_local_home().await;
    replaced
        .retain_local_home(local::LocalHostIntent::JoinOnly, &active, |_| {})
        .await
        .unwrap();
    let original = fs::read(&config).unwrap();
    replaced
        .finish_local_home_startup(launch, Ok(initial))
        .await;
    assert_eq!(fs::read(&config).unwrap(), original);
    assert!(!skill.is_symlink());
    replaced.detach_local_home().await;

    let blocked = RemoteRoutes::client_only(runtime_config.to_owned());
    let launch = blocked.begin_local_home_startup().unwrap();
    let admitted = blocked
        .retain_local_home(local::LocalHostIntent::JoinOnly, &active, |_| {})
        .await
        .unwrap();
    let writer = fs::File::open(home).unwrap();
    writer.lock().unwrap();
    blocked
        .finish_local_home_startup(launch, Ok(admitted))
        .await;
    assert_eq!(fs::read(&config).unwrap(), original);
    assert!(!skill.is_symlink());
    drop(writer);
    assert!(blocked.begin_local_home_startup().is_none());
    blocked.detach_local_home().await;

    // This Desktop joined an already live server. A concurrent read of
    // installation evidence may overlap startup without looking like an
    // update. Capture the config before any Settings request.
    let reader = fs::File::open(home).unwrap();
    reader.lock_shared().unwrap();
    let launch = routes.begin_local_home_startup().unwrap();
    routes.finish_local_home_startup(launch, Ok(host)).await;
    drop(reader);
    let restored = fs::read_to_string(&config).unwrap();
    assert!(restored.starts_with("# keep"));
    assert!(restored.contains("env_vars = [\"SVODE_MCP_MANAGED_AGENT_TOKEN\"]"));
    assert!(!restored.contains("SVODE_MCP_ROUTINE_CALLER_TOKEN"));
    assert_eq!(
        fs::read_link(&skill).unwrap(),
        home.join(".svode/current/plugins/svode/skills/svode")
    );
    assert!(routes.begin_local_home_startup().is_none());
    // A second window on this Desktop cannot repeat the startup mutation.
    fs::remove_file(&skill).unwrap();
    routes
        .retain_local_home(
            local::LocalHostIntent::JoinOnly,
            &crate::mcp::active::ActiveProjectState::new(),
            |_| {},
        )
        .await
        .unwrap();
    assert!(!skill.is_symlink());
    let status = host_call(routes, "mcp_get_status", json!({})).await;
    assert!(skill.is_symlink());
    assert!(
        status["clients"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == "codex" && entry["complete"] == true)
    );
    assert_eq!(fs::read_to_string(config).unwrap(), restored);
    host_call(routes, "mcp_remove_client", json!({"client":"codex"})).await;
}

fn fake_providers(home: &Path) -> PathBuf {
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(home.join(".svode")).unwrap();
    let mut paths = Map::new();
    for agent in AgentAdapterKind::ALL {
        let path = bin.join(agent.executable());
        let args = AdapterRuntimeRegistry
            .sign_in_arguments(agent)
            .unwrap()
            .join(" ");
        svode_testkit::write_executable(
            &path,
            format!(
                r#"#!/bin/sh
case "$*" in
  --version|version) echo '1.2.3'; exit 0;;
  'login status'|'auth status --json') test -f "$HOME/synthetic-signed-in"; exit $?;;
  'status --format json') echo '{{"isAuthenticated":false}}'; exit 0;;
esac
if [ "$*" = '{args}' ]; then
  printf '%s:%s\n' '{id}' "$*" >> "$HOME/fixture-sign-in-starts"
  printf 'FIXTURE_LOGIN_{id}\n'
  IFS= read -r reply
  if [ "$reply" = fixture-input ]; then touch "$HOME/synthetic-signed-in"; echo FIXTURE_DONE; fi
  if [ "$reply" = fixture-fail ]; then echo FIXTURE_FAILED; exit 17; fi
  exit 0
fi
exit 1
"#,
                id = agent.as_str()
            ),
        )
        .unwrap();
        paths.insert(agent.as_str().into(), json!(path));
    }
    fs::write(
        home.join(".svode/local.json"),
        serde_json::to_vec(&json!({"agent":{"cliPaths":paths}})).unwrap(),
    )
    .unwrap();
    let shell = bin.join("fixture-shell");
    svode_testkit::write_executable(
        &shell,
        "#!/bin/sh\n[ \"$1\" != -l ] || shift\nexec /bin/sh \"$@\"\n",
    )
    .unwrap();
    shell
}

async fn receive_until(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let event = events.recv().await.unwrap();
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .unwrap()
}
fn output_contains(item: &Value, name: &str) -> bool {
    item["value"]["data"]
        .as_str()
        .is_some_and(|data| data.contains(name))
        || item["value"]["chunks"].as_array().is_some_and(|chunks| {
            chunks.iter().any(|chunk| {
                chunk["data"]
                    .as_str()
                    .is_some_and(|data| data.contains(name))
            })
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_device_agents_integrations_and_private_sign_in_use_host() {
    let Some(binary) = binary() else {
        return;
    };
    tokio::time::timeout(Duration::from_secs(150), async {
        let fixture=tempfile::Builder::new().prefix("sv-agents-").tempdir_in("/tmp").unwrap();
        let home=fixture.path().canonicalize().unwrap().join("home");
        let shell=fake_providers(&home);
        let path=format!("{}:/usr/bin:/bin:/usr/sbin:/sbin",home.join("bin").display());
        #[cfg(target_os="macos")]
        let config=home.join("Library/Application Support/svode-test");
        #[cfg(target_os="linux")]
        let config=home.join("config/svode-test");
        fs::create_dir_all(&config).unwrap();
        let project=fixture.path().canonicalize().unwrap().join("project");
        scaffold::scaffold(&project,"Fixture","","",scaffold::Storage::Own).unwrap();
        let child=project.join("notes");
        scaffold::scaffold(&child,"Notes","","",scaffold::Storage::Inherited).unwrap();
        let child_id=scaffold::connect_child(&project,"notes","Notes","",None).unwrap().id;
        fs::write(child.join("note.txt"),"fixture").unwrap();
        registry::add(&config,"project",project.to_str().unwrap()).unwrap();
        let routes=RemoteRoutes::client_only(config.clone());
        assert!(matches!(routes.start_local_sign_in("home",AgentAdapterKind::Codex).await,Err(RuntimeError::RuntimeUnavailable)));
        ensure_protected_anchor(&config);
        let startup=svode_runtime::local::lock_startup(&config).await.unwrap();
        fs::write(startup.directory().join("demand.json"),serde_json::to_vec(&json!({"paths":[],"guarantees":Guarantees{
            mode:RuntimeMode::OnDemand,supervisor:Supervisor::Detached,last_logout:LoginSurvival::Unknown,boot_start:BootStart::NotStarted,condition:HostCondition::NoUserManager,action:OwnerAction::ConfigureSupervisor,
        }})).unwrap()).unwrap();
        drop(startup);
        let mut server=Command::new(&binary).arg("--serve-on-demand").env("HOME",&home).env("XDG_CONFIG_HOME",home.join("config")).env("XDG_DATA_HOME",home.join("data")).env("SVODE_PRODUCT_IDENTIFIER","svode-test").env("GIT_CONFIG_GLOBAL",home.join(".gitconfig")).env("GIT_CONFIG_NOSYSTEM","1").env("PATH",&path).env("SHELL",&shell).stdout(Stdio::null()).kill_on_drop(true).spawn().unwrap();
        let observer=tokio::time::timeout(Duration::from_secs(10),async { loop { if let Ok(host)=routes.local_host(local::LocalHostIntent::JoinOnly).await { break host; } assert!(server.try_wait().unwrap().is_none()); tokio::time::sleep(Duration::from_millis(25)).await; } }).await.unwrap();
        assert!(matches!(routes.try_prepared_host_device_agents("home","agent_default_set",&json!({"defaultAgent":null}),None,&package()).await,Err(RuntimeError::RuntimeUnavailable)));
        assert_eq!(svode_runtime::inspect_operation("mcp_get_status", &json!({}), |_, route|route.kind).unwrap(),svode_runtime::Kind::Change);
        // Passive JoinOnly status retains actual reconcile work but does
        // not acquire a Home automation hold or start any provider.
        assert!(host_call(&routes,"mcp_get_status",json!({})).await["clients"].is_array());
        let (tx,mut notifications)=tokio::sync::mpsc::unbounded_channel();
        let retained=routes.retain_local_home(local::LocalHostIntent::JoinOnly, &crate::mcp::active::ActiveProjectState::new(), move |signal| { let _=tx.send(serde_json::to_value(signal).unwrap()); }).await.unwrap();
        install_synthetic_mcp_artifacts(&home);
        check_startup_repair(&routes, retained, &home, &config).await;
        let first=routes.open_local_project("root",routes.local_host(local::LocalHostIntent::JoinOnly).await.unwrap(),project.clone()).await.unwrap();
        let channel=first.connect().await.unwrap();
        while notifications.try_recv().is_ok() {}
        assert!(channel.hello().capabilities.contains(&Capability::LocalAgentSignIn));
        let setups=host_call(&routes,"agent_setup_list",json!({})).await;
        assert_eq!(setups.as_array().unwrap().len(),AgentAdapterKind::ALL.len());
        // Probes are passive, even though their synthetic executables exist.
        assert!(!home.join("fixture-sign-in-starts").exists());
        let custom=json!({"name":"Fixture only","command":"/bin/sh","args":["-c","exit 1"],"env":{}});
        let added=host_call(&routes,"agent_custom_add",json!({"definition":custom,"checked":false})).await;
        let id=added["agent"].as_str().expect("custom id").to_owned();
        let rows=observer.call("agent_custom_list",json!({})).await.unwrap();
        assert!(rows.to_string().contains(&id));
        let _ = host_call(&routes,"agent_custom_check",json!({"agent":id,"definition":custom})).await;
        let edited=json!({"name":"Fixture edited","command":"/bin/sh","args":["-c","exit 1"],"env":{}});
        let _=host_call(&routes,"agent_custom_update",json!({"agent":id,"definition":edited,"checked":false})).await;
        let _=host_call(&routes,"agent_custom_set_enabled",json!({"agent":id,"enabled":false})).await;
        assert!(observer.call("agent_adapters_list_identities",json!({})).await.unwrap().to_string().contains("Fixture edited"));
        let _=host_call(&routes,"agent_custom_set_enabled",json!({"agent":id,"enabled":true})).await;
        let _=host_call(&routes,"agent_default_set",json!({"defaultAgent":{"agent":id,"settings":[]}})).await;
        assert_eq!(observer.call("agent_default_get",json!({})).await.unwrap()["agent"],id);
        let _=host_call(&routes,"agent_setup_chat_agents",json!({})).await;
        let enabled=host_call(&routes,"agent_setup_enable",json!({"agent":"opencode"})).await;
        assert_eq!(enabled["enabled"],true);
        let disabled=host_call(&routes,"agent_setup_disable",json!({"agent":"opencode"})).await;
        assert_eq!(disabled["enabled"],false);
        assert!(routes.try_prepared_host_device_agents("home","agent_setup_update_adapter",&json!({"agent":"opencode"}),None,&package()).await.is_err());
        let _=host_call(&routes,"agent_setup_remove_adapter",json!({"agent":"codex"})).await;
        let _=host_call(&routes,"agent_custom_remove",json!({"agent":id})).await;
        assert!(!observer.call("agent_custom_list",json!({})).await.unwrap().to_string().contains(&id));
        assert_eq!(receive_until(&mut notifications,|v|v["name"]=="agents:custom-changed").await["name"],"agents:custom-changed");
        assert_eq!(receive_until(&mut notifications,|v|v["name"]=="agents:enabled-changed").await["name"],"agents:enabled-changed");

        let status=host_call(&routes,"mcp_get_status",json!({})).await;
        assert!(status["manualConfig"]["command"].as_str().unwrap().starts_with(home.to_str().unwrap()));
        let doctor=host_call(&routes,"mcp_run_doctor",json!({})).await;
        assert_eq!(doctor["bridgeCompatible"],json!(true));
        let _=host_call(&routes,"mcp_install_client",json!({"client":"kimi-code"})).await;
        let config_file=home.join(".kimi-code/mcp.json");
        assert!(fs::read_to_string(&config_file).unwrap().contains("svode"));
        let _=host_call(&routes,"mcp_remove_client",json!({"client":"kimi-code"})).await;
        assert!(!fs::read_to_string(&config_file).unwrap_or_default().contains("svode"));
        let _=host_call(&routes,"mcp_remove_shared_skill",json!({})).await;
        let active=crate::mcp::active::ActiveProjectState::new();
        let context=routes.set_prepared_mcp_context(&active,"root",false, project.to_str().unwrap(),Some(child_id.clone()),Some(child.to_string_lossy().into_owned())).unwrap();
        assert_eq!(context.active_space_path,child.to_string_lossy());
        assert!(routes.set_prepared_mcp_context(&active,"root",false, project.to_str().unwrap(),Some(child_id.clone()),Some(home.to_string_lossy().into_owned())).is_err());
        assert!(first.call("mcp_get_status",json!({"projectPath":project}),None).await.is_ok());

        // Exactly the old local registry variants, all from this process's
        // isolated HOME. No actual credential or browser action is used.
        for agent in AgentAdapterKind::ALL {
            let login=routes.start_local_sign_in("home",agent).await.unwrap();
            let pty=login.session.pty_id.clone();
            let instance=login.host_instance_id;
            let (tx,mut events)=tokio::sync::mpsc::unbounded_channel();
            let view=routes.attach_local_sign_in("home",instance,pty.clone(),0,Stream::new(move |json|tx.send(serde_json::from_str(&json).unwrap()).is_ok())).await.unwrap();
            let snapshot=receive_until(&mut events,|event|event["kind"]=="snapshot").await;
            let grant=snapshot["value"]["writer"]["grant"].clone();
            assert!(grant.is_string());
            let marker=format!("FIXTURE_LOGIN_{}",agent.as_str());
            if !output_contains(&snapshot,&marker) { receive_until(&mut events,|v|output_contains(v,&marker)).await; }
            assert_eq!(routes.start_local_sign_in("home",agent).await.unwrap().session.pty_id,pty);
            let list=first.call("terminal_list",json!({"projectPath":project}),None).await.unwrap();
            assert!(list.as_array().unwrap().is_empty(),"private PTY leaked to project list");
            assert!(matches!(routes.call_local_sign_in(uuid::Uuid::new_v4(),local_sign_in::WRITE,json!({"ptyId":pty,"grant":grant,"data":"never"})).await,Err(RuntimeError::RuntimeRestarted)));
            let mut grant=grant;
            if agent==AgentAdapterKind::Codex {
                // A second attachment of this OS-local owner revokes the
                // first writer. Another project cannot address the login.
                let mut second=channel.follow(RequestAddress::Host,Capability::LocalAgentSignIn,pty.clone(),None).await.unwrap();
                let second_snapshot=second.next().await.unwrap().unwrap();
                assert!(matches!(second_snapshot,PositionedItem::Snapshot{..}));
                assert!(routes.call_local_sign_in(instance,local_sign_in::WRITE,json!({"ptyId":pty,"grant":grant,"data":"must-refuse\n"})).await.is_err());
                drop(second);
                grant=receive_until(&mut events,|v|v["value"]["type"]=="writer" && v["value"]["writer"]["grant"].is_string()).await["value"]["writer"]["grant"].clone();
                routes.detach_local_sign_in("home",view);
                routes.detach_local_home().await;
                let status = channel.call(RequestAddress::Host, svode_runtime::lifecycle::STATUS_OPERATION, Map::new()).await.unwrap();
                assert!(status["work"].to_string().contains(local_sign_in::START));
                assert!(matches!(routes.call_local_sign_in(instance,local_sign_in::WRITE,json!({"ptyId":pty,"grant":grant,"data":"never"})).await,Err(RuntimeError::RuntimeUnavailable)));
                let (notify,new_notifications)=tokio::sync::mpsc::unbounded_channel();
                routes.retain_local_home(local::LocalHostIntent::JoinOnly, &crate::mcp::active::ActiveProjectState::new(), move |signal|{let _=notify.send(serde_json::to_value(signal).unwrap());}).await.unwrap();
                notifications=new_notifications;
                assert_eq!(routes.start_local_sign_in("home",agent).await.unwrap().session.pty_id,pty);
                let (tx,new_events)=tokio::sync::mpsc::unbounded_channel();
                let _=routes.attach_local_sign_in("home",instance,pty.clone(),0,Stream::new(move |json|tx.send(serde_json::from_str(&json).unwrap()).is_ok())).await.unwrap();
                events=new_events;
                grant=receive_until(&mut events,|v|v["kind"]=="snapshot").await["value"]["writer"]["grant"].clone();
            }
            routes.call_local_sign_in(instance,local_sign_in::RESIZE,json!({"ptyId":pty,"grant":grant,"cols":80,"rows":25})).await.unwrap();
            assert!(routes.call_local_sign_in(instance,local_sign_in::PATHS,json!({"ptyId":pty,"grant":grant,"paths":[child.join("note.txt")]})).await.unwrap().as_str().unwrap().contains("note.txt"));
            let resource=json!({"version":1,"kind":"file","projectPath":project,"spacePath":child,"relativePath":"note.txt"});
            assert!(routes.call_local_sign_in(instance,local_sign_in::RESOURCES,json!({"ptyId":pty,"grant":grant,"resources":[resource]})).await.unwrap().as_str().unwrap().contains("note.txt"));
            assert!(routes.call_local_sign_in(instance,local_sign_in::RESOURCES,json!({"ptyId":pty,"grant":grant,"resources":[{"version":1,"kind":"file","projectPath":home,"spacePath":home,"relativePath":"note.txt"}]})).await.is_err());
            while notifications.try_recv().is_ok() {}
            routes.call_local_sign_in(instance,local_sign_in::WRITE,json!({"ptyId":pty,"grant":grant,"data":"fixture-input\n"})).await.unwrap();
            receive_until(&mut events,|v|output_contains(v,"FIXTURE_DONE")).await;
            // Provider returned: actual exit, work released and readiness
            // invalidated before the user dismisses the private dialog.
            receive_until(&mut events,|v|v["value"]["type"]=="exit").await;
            let state=channel.call(RequestAddress::Host,svode_runtime::lifecycle::STATUS_OPERATION,Map::new()).await.unwrap();
            assert!(!state["work"].to_string().contains(local_sign_in::START));
            receive_until(&mut notifications,|v|v["name"]=="agents:enabled-changed").await;
            routes.call_local_sign_in(instance,local_sign_in::CLOSE,json!({"ptyId":pty})).await.unwrap();
        }
        let log=fs::read_to_string(home.join("fixture-sign-in-starts")).unwrap();
        let expected=AgentAdapterKind::ALL.into_iter().map(|agent|format!("{}:{}",agent.as_str(),AdapterRuntimeRegistry.sign_in_arguments(agent).unwrap().join(" "))).collect::<Vec<_>>().join("\n");
        assert_eq!(log.trim_end(),expected);
        assert!(home.join("synthetic-signed-in").is_file());
        let checked=host_call(&routes,"agent_setup_list",json!({})).await;
        let checked_codex=checked.as_array().unwrap().iter().find(|row|row["agent"]=="codex").unwrap();
        assert_eq!(checked_codex["cli"]["authenticated"],true);
        fs::remove_file(home.join("synthetic-signed-in")).unwrap();

        // Failed provider exit is not readiness. Retain a sanitized result
        // for a late attachment and never start again without explicit Retry.
        let failed=routes.start_local_sign_in("home",AgentAdapterKind::Codex).await.unwrap();
        let pty=failed.session.pty_id.clone();
        let instance=failed.host_instance_id;
        let (tx,mut events)=tokio::sync::mpsc::unbounded_channel();
        let _=routes.attach_local_sign_in("home",instance,pty.clone(),0,Stream::new(move |json|tx.send(serde_json::from_str(&json).unwrap()).is_ok())).await.unwrap();
        let snapshot=receive_until(&mut events,|v|v["kind"]=="snapshot").await;
        let grant=snapshot["value"]["writer"]["grant"].clone();
        if !output_contains(&snapshot,"FIXTURE_LOGIN_codex") { receive_until(&mut events,|v|output_contains(v,"FIXTURE_LOGIN_codex")).await; }
        routes.call_local_sign_in(instance,local_sign_in::WRITE,json!({"ptyId":pty,"grant":grant,"data":"fixture-fail\n"})).await.unwrap();
        let failure=receive_until(&mut events,|v|v["value"]["type"]=="error").await;
        assert!(failure["value"]["message"].as_str().unwrap().contains("code 17"));
        receive_until(&mut events,|v|v["value"]["type"]=="exit").await;
        let state=channel.call(RequestAddress::Host, svode_runtime::lifecycle::STATUS_OPERATION, Map::new()).await.unwrap();
        assert!(!state["work"].to_string().contains(local_sign_in::START));
        let mut late=channel.follow(RequestAddress::Host,Capability::LocalAgentSignIn,pty.clone(),None).await.unwrap();
        let PositionedItem::Snapshot { value, .. }=late.next().await.unwrap().unwrap() else {panic!("expected settled snapshot")};
        assert_eq!(value["live"],false);
        assert!(value["error"].as_str().unwrap().contains("code 17"));
        let checked=host_call(&routes,"agent_setup_list",json!({})).await;
        let checked_codex=checked.as_array().unwrap().iter().find(|row|row["agent"]=="codex").unwrap();
        assert_eq!(checked_codex["cli"]["authenticated"],false);
        assert_eq!(fs::read_to_string(home.join("fixture-sign-in-starts")).unwrap().lines().count(),AgentAdapterKind::ALL.len()+1);
        routes.call_local_sign_in(instance,local_sign_in::CLOSE,json!({"ptyId":pty})).await.unwrap();
        let retried=routes.start_local_sign_in("home",AgentAdapterKind::Codex).await.unwrap();
        assert_ne!(retried.session.pty_id,pty);
        // Explicit cancellation is valid even before the renderer attaches.
        routes.call_local_sign_in(instance,local_sign_in::CLOSE,json!({"ptyId":retried.session.pty_id})).await.unwrap();
        let state=channel.call(RequestAddress::Host, svode_runtime::lifecycle::STATUS_OPERATION, Map::new()).await.unwrap();
        assert!(!state["work"].to_string().contains(local_sign_in::START));


        // A paired owner-device stdio channel is not local sign-in authority,
        // even on this same fixture machine and OS account.
        let mut bridge=Command::new(&binary).args(["stdio-bridge","--join-only"]).env("HOME",&home).env("XDG_CONFIG_HOME",home.join("config")).env("XDG_DATA_HOME",home.join("data")).env("SVODE_PRODUCT_IDENTIFIER","svode-test").env("PATH",&path).env("SHELL",&shell).stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let mut output=tokio::io::BufReader::new(bridge.stdout.take().unwrap());
        svode_runtime::ssh_bridge::wait_for_ready(&mut output,Duration::from_secs(5)).await.unwrap();
        let paired=ChannelClient::connect_owner(tokio::io::join(output,bridge.stdin.take().unwrap()),svode_runtime::channel::ClientHello { generations:svode_runtime::channel::SUPPORTED_GENERATIONS,client_class:svode_runtime::channel::ClientClass::Desktop,build:"private fixture".into() },svode_core::runtime::identity::DeviceIdentity{id:uuid::Uuid::new_v4(),name:"Paired fixture".into()},Some(first.machine_id())).await.unwrap();
        paired.confirm_owner_profile(&svode_core::runtime::identity::ParticipantProfile{name:"Fixture".into(),email:"fixture@example.invalid".into()}).await.unwrap();
        assert!(!paired.hello().capabilities.contains(&Capability::LocalAgentSignIn));
        assert!(paired.call(RequestAddress::Host,"mcp_get_status",Map::new()).await.is_err());
        assert!(paired.call(RequestAddress::Host,local_sign_in::START,Map::from_iter([("agent".into(),json!("codex"))])).await.is_err());
        let (key, _admitted)=routes.prepare_authenticated_copy(first.address.clone(),paired,Arc::new(||panic!("unexpected reconnection")));
        let external=routes.project_copy(&key).unwrap();
        external.connect().await.unwrap();
        routes.bind("external",external.clone());
        assert!(matches!(routes.start_local_sign_in("external",AgentAdapterKind::Codex).await,Err(RuntimeError::CapabilityUnavailable)));
        assert!(matches!(routes.try_prepared_host_device_agents("external","agent_default_get",&json!({}),Some(external.copy_session().unwrap()+1),&package()).await,Err(RuntimeError::RuntimeRestarted)));
        assert!(routes.try_prepared_host_device_agents("external","agent_default_get",&json!({}),external.copy_session(),&package()).await.is_ok());
        // The exact admitted linked local route, unlike an unqualified
        // external-window request, may present this installation's private
        // sign-in owner. A paired route, old instance/owner/lease is denied.
        let participant=channel.hello().caller.participant_id;
        let instance=channel.hello().instance_id;
        assert!(routes.start_sign_in_for_linked_route(&external,participant,instance,AgentAdapterKind::Codex,||true).await.is_err());
        assert!(routes.start_sign_in_for_linked_route(&first,uuid::Uuid::new_v4(),instance,AgentAdapterKind::Codex,||true).await.is_err());
        assert!(routes.start_sign_in_for_linked_route(&first,participant,uuid::Uuid::new_v4(),AgentAdapterKind::Codex,||true).await.is_err());
        assert!(routes.start_sign_in_for_linked_route(&first,participant,instance,AgentAdapterKind::Codex,||false).await.is_err());
        let linked=routes.start_sign_in_for_linked_route(&first,participant,instance,AgentAdapterKind::Codex,||routes.current("external",&external)).await.unwrap();
        assert_eq!(linked.host_instance_id,instance);
        let login=routes.start_local_sign_in("home",AgentAdapterKind::Codex).await.unwrap();
        assert_eq!(linked.session.pty_id,login.session.pty_id,"same existing private owner");
        routes.call_local_sign_in(instance,local_sign_in::CLOSE,json!({"ptyId":linked.session.pty_id})).await.unwrap();
        routes.detach_local_home().await;
        assert!(matches!(routes.start_local_sign_in("home",AgentAdapterKind::Codex).await,Err(RuntimeError::RuntimeUnavailable)));
        server.kill().await.unwrap();
    }).await.unwrap();
}
