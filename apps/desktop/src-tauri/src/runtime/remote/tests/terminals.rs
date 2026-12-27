//! Real prepared local PTYs, with no renderer, user shell profile or agent
//! account. The test drives the actual window route and server owner.
use super::*;
use local::LocalHostIntent::JoinOnly;
use svode_agents::host::AgentSetupHost;
use svode_core::agent_adapters::AgentAdapterKind;
use svode_core::git::policy::{GitUserPolicy, write_user_policy};
use svode_protocol::{OperationKey, RequestAddress, stream::PositionedItem};
use svode_runtime::agent_sessions::test_support::{hermes_session, hermes_store};
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LifecycleStatus, LoginSurvival, OwnerAction, RuntimeMode,
    Supervisor, Work,
};
use svode_runtime::stream::Stream;

async fn routed(
    routes: &RemoteRoutes,
    window: &str,
    operation: &str,
    params: Value,
) -> Result<Value, RuntimeError> {
    let route = routes.route_call(window, operation, &params)?.unwrap();
    route.call(operation, params, None).await
}

struct View {
    subscription: Value,
    events: tokio::sync::mpsc::UnboundedReceiver<Value>,
    position: u64,
}

impl View {
    async fn next(&mut self) -> Value {
        let value = tokio::time::timeout(Duration::from_secs(15), self.events.recv())
            .await
            .expect("terminal stream update")
            .expect("stream still attached");
        if let Some(position) = value["position"].as_u64() {
            assert!(
                position >= self.position,
                "ordered terminal stream: {value}"
            );
            self.position = position;
        }
        value
    }

    async fn snapshot(&mut self) -> Value {
        let update = self.next().await;
        assert_eq!(update["kind"], "snapshot");
        update["value"].clone()
    }

    async fn writer(&mut self) -> Value {
        loop {
            let update = self.next().await;
            if update["kind"] == "delta" && update["value"]["type"] == "writer" {
                return update["value"]["writer"].clone();
            }
        }
    }

    async fn output_until(&mut self, marker: &str) -> String {
        let mut output = String::new();
        loop {
            let item = self.next().await;
            if item["value"]["type"] == "output" {
                output.push_str(item["value"]["data"].as_str().unwrap());
            }
            if output.contains(marker) {
                return output;
            }
        }
    }
}

async fn attach(
    routes: &RemoteRoutes,
    window: &str,
    project: &Path,
    pty: &Value,
    after: u64,
) -> Result<View, RuntimeError> {
    let params = json!({"projectPath":project,"ptyId":pty,"after":after});
    let route = routes
        .route_call(window, "terminal_subscribe", &params)?
        .unwrap();
    let (tx, events) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let subscription = route
        .call(
            "terminal_subscribe",
            params,
            Some(Stream::new(move |value| {
                tx.send(serde_json::from_str(&value).unwrap()).is_ok()
            })),
        )
        .await?;
    Ok(View {
        subscription,
        events,
        position: after,
    })
}

fn git(home: &Path, project: &Path, args: &[&str]) {
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(project)
            .args(args)
            .env("HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap()
            .success()
    );
}

async fn marker(path: &Path) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("actual shell finished writing marker");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_terminals_share_exact_owner_and_survive_client_exit() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(180), exercise(binary))
        .await
        .expect("prepared native PTY scenario");
}

async fn exercise(binary: PathBuf) {
    let fixture = tempfile::Builder::new()
        .prefix("sv-pty-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let home = root.join("home");
    let config = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/svode-test")
    } else {
        home.join("config/svode-test")
    };
    let data = if cfg!(target_os = "macos") {
        config.clone()
    } else {
        home.join("data/svode-test")
    };
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&data).unwrap();
    let actual = root.join("actual");
    let alias = root.join("alias");
    let other = root.join("other");
    let make = |project: &Path| {
        scaffold::scaffold(project, "Project", "", "", scaffold::Storage::Own).unwrap();
        let child = project.join("notes");
        scaffold::scaffold(&child, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
        let id = scaffold::connect_child(project, "notes", "Notes", "", None)
            .unwrap()
            .id;
        fs::write(child.join("File ' quote.md"), "fixture").unwrap();
        git(&home, project, &["init", "-q"]);
        git(&home, project, &["config", "user.name", "PTY Fixture"]);
        git(
            &home,
            project,
            &["config", "user.email", "pty@example.invalid"],
        );
        git(&home, project, &["add", "."]);
        git(&home, project, &["commit", "-qm", "Fixture"]);
        id
    };
    let child_id = make(&actual);
    make(&other);
    fs::copy(
        actual.join(".svode/config.json"),
        other.join(".svode/config.json"),
    )
    .unwrap();
    for project in [&actual, &other] {
        svode_core::git::ops::ensure_svode_gitignore(project).unwrap();
        svode_core::storage::local_rules::repair_local_rules(
            &svode_core::git::cli::GitCli::detect().unwrap(),
            project,
        )
        .await
        .unwrap();
        write_user_policy(
            project,
            &GitUserPolicy {
                auto_commit_content: true,
                auto_commit_system: true,
                auto_commit_structural: true,
                auto_sync: false,
            },
        )
        .unwrap();
        git(&home, project, &["add", "--all"]);
        git(
            &home,
            project,
            &["commit", "--allow-empty", "-qm", "Baseline"],
        );
    }
    symlink(&actual, &alias).unwrap();
    registry::add(&config, "first", alias.to_str().unwrap()).unwrap();
    registry::add(&config, "other", other.to_str().unwrap()).unwrap();
    let child = alias.join("notes");
    let actual_child = actual.join("notes");
    let foreign_child = other.join("notes");
    let device_file = root.join("Device ' file.md");
    fs::write(&device_file, "device bytes").unwrap();
    // A synthetic local native CLI record exercises re-entry without real
    // providers. Same command is also recognized in the managed catalogue.
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let hermes_home = home.join(".hermes");
    let launches = root.join("launches");
    let fake = bin.join("hermes");
    svode_testkit::write_executable(&fake, format!(r#"#!/bin/sh
case "$*" in *--version*) printf 'Hermes Agent (2026.9.24)\n'; exit 0;; *--resume*) ;; *) exit 1;; esac
printf '%s\n' "$*" >> '{}'
printf 'MANAGED_READY:%s:%s\n' "$$" "$PWD"
IFS= read -r line
printf 'MANAGED_DONE\n'
"#, launches.display())).unwrap();
    let shell = root.join("shell");
    // Both login probes must see the synthetic environment; the system
    // login profile may replace PATH before the fake Hermes is resolved.
    svode_testkit::write_executable(&shell, format!("#!/bin/sh\nexport HOME='{}'\nexport HERMES_HOME='{}'\nexport PATH='{}':\"$PATH\"\ncase \"$*\" in *SVODE_ENV*) printf '\\0SVODE_ENV\\0'; /usr/bin/env -0; exit ;; *SVODE_PATH*) printf '\\0SVODE_PATH\\0%s\\0' \"$PATH\"; exit ;; esac\nexec /bin/sh \"$@\"\n",home.display(),hermes_home.display(),bin.display())).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 600;
    let db = hermes_home.join("state.db");
    let sql = hermes_session(
        "resume-original",
        "cli",
        Some(actual_child.to_str().unwrap()),
        &format!("started_at={now}, last_activity_at={now}"),
    );
    tokio::task::spawn_blocking(move || hermes_store(&db, &sql))
        .await
        .unwrap();
    let setup = AgentSetupHost::new(&data, config.clone());
    for adapter in AgentAdapterKind::ALL {
        setup
            .set_choice(adapter.as_str(), adapter == AgentAdapterKind::Hermes)
            .unwrap();
    }
    drop(setup);
    ensure_server_profile(&config);
    let startup = svode_runtime::local::lock_startup(&config).await.unwrap();
    fs::write(startup.directory().join("demand.json"),serde_json::to_vec(&json!({"paths":[],"guarantees":Guarantees{mode:RuntimeMode::OnDemand,supervisor:Supervisor::Detached,last_logout:LoginSurvival::Unknown,boot_start:BootStart::NotStarted,condition:HostCondition::NoUserManager,action:OwnerAction::ConfigureSupervisor}})).unwrap()).unwrap();
    drop(startup);
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut server = Command::new(binary)
        .arg("--serve-on-demand")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
        .env("SHELL", &shell)
        .env("HERMES_HOME", &hermes_home)
        .env("PATH", path)
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let routes = RemoteRoutes::client_only(config.clone());
    let host = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(host) = routes.local_host(JoinOnly).await {
                break host;
            }
            assert!(server.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let first = routes
        .open_local_project("first", host, alias.clone())
        .await
        .unwrap();
    let reader = routes
        .open_local_project(
            "reader",
            routes.local_host(JoinOnly).await.unwrap(),
            actual.clone(),
        )
        .await
        .unwrap();
    let different = routes
        .open_local_project(
            "other",
            routes.local_host(JoinOnly).await.unwrap(),
            other.clone(),
        )
        .await
        .unwrap();
    assert_eq!(first.address, reader.address);
    assert_ne!(first.address, different.address);
    let call = |op, params| routed(&routes, "first", op, params);
    let read = |op, params| routed(&routes, "reader", op, params);
    let wrong = |op, params| routed(&routes, "other", op, params);
    let one = call(
        "terminal_spawn",
        json!({"projectPath":alias,"spacePath":child,"cols":80,"rows":24}),
    )
    .await
    .unwrap();
    let two = wrong(
        "terminal_spawn",
        json!({"projectPath":other,"spacePath":foreign_child,"cols":80,"rows":24}),
    )
    .await
    .unwrap();
    let id = one["ptyId"].clone();
    let other_id = two["ptyId"].clone();
    assert_eq!(one["projectAddress"], json!(first.address));
    assert_eq!(one["spaceId"], json!(child_id));
    assert_eq!(one["cwd"], json!(child));
    assert_eq!(two["projectAddress"], json!(different.address));
    assert_eq!(two["spaceId"], json!(child_id));
    assert_eq!(two["cwd"], json!(foreign_child));
    let instance = one["instanceId"]
        .as_str()
        .unwrap()
        .parse::<uuid::Uuid>()
        .unwrap();
    assert_eq!(
        read("terminal_list", json!({"projectPath":actual}))
            .await
            .unwrap()[0]["ptyId"],
        id
    );
    assert_eq!(
        read("terminal_list", json!({"projectPath":actual}))
            .await
            .unwrap()[0]["cwd"],
        json!(actual_child)
    );
    assert_ne!(id, other_id);
    assert!(attach(&routes, "other", &other, &id, 0).await.is_err());
    assert!(
        wrong("terminal_kill", json!({"projectPath":other,"ptyId":id}))
            .await
            .is_err()
    );
    let mut a = attach(&routes, "first", &alias, &id, 0).await.unwrap();
    let old = a.snapshot().await["writer"]["grant"].clone();
    assert!(!old.is_null());
    let pid_path = root.join("shell.pid");
    call("terminal_write",json!({"projectPath":alias,"ptyId":id,"grant":old,"data":format!("stty -echo; printf '%s' \"$$\" > '{}'\r",pid_path.display())})).await.unwrap();
    let pid: u32 = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(contents) = fs::read_to_string(&pid_path)
                && let Ok(pid) = contents.parse()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let mut b = attach(&routes, "reader", &actual, &id, 0).await.unwrap();
    let current = b.snapshot().await["writer"]["grant"].clone();
    assert!(!current.is_null() && current != old);
    assert!(a.writer().await["grant"].is_null());
    for (op, params) in [
        (
            "terminal_write",
            json!({"projectPath":alias,"ptyId":id,"grant":old,"data":"must-not-execute\r"}),
        ),
        (
            "terminal_resize",
            json!({"projectPath":alias,"ptyId":id,"grant":old,"cols":11,"rows":5}),
        ),
    ] {
        assert!(call(op, params).await.is_err());
    }
    read(
        "terminal_resize",
        json!({"projectPath":actual,"ptyId":id,"grant":current,"cols":111,"rows":31}),
    )
    .await
    .unwrap();
    read("terminal_write",json!({"projectPath":actual,"ptyId":id,"grant":current,"data":"printf '\\nSIZE:'; stty size; printf '\\nREADER:%s\\n' \"$$\"\r"})).await.unwrap();
    let output = b.output_until(&format!("READER:{pid}")).await;
    assert!(
        output.contains("SIZE:31 111"),
        "real tty dimensions: {output:?}"
    );
    let quoted = call(
        "terminal_prepare_paths",
        json!({"projectPath":alias,"ptyId":id,"paths":[device_file]}),
    )
    .await
    .unwrap();
    assert!(quoted.as_str().unwrap().contains("Device '"));
    let resource=call("terminal_prepare_resource_paths",json!({"projectPath":alias,"spacePath":child,"ptyId":id,"version":1,"resourceKind":"file","relativePath":"File ' quote.md"})).await.unwrap();
    assert!(
        resource
            .as_str()
            .unwrap()
            .contains(actual_child.to_str().unwrap())
    );
    assert!(call("terminal_prepare_resource_paths",json!({"projectPath":alias,"spacePath":foreign_child,"ptyId":id,"version":1,"resourceKind":"file","relativePath":"File ' quote.md"})).await.is_err());
    assert!(call("terminal_prepare_resource_paths",json!({"projectPath":alias,"spacePath":child,"ptyId":id,"version":1,"resourceKind":"file","relativePath":"../../Device ' file.md"})).await.is_err());
    // Release the newer same-device view. The original view takes a fresh
    // grant without recreating the process.
    read(
        "terminal_unsubscribe",
        json!({"projectPath":actual,"subscription":b.subscription}),
    )
    .await
    .unwrap();
    drop(b);
    let grant = a.writer().await["grant"].clone();
    assert!(!grant.is_null() && grant != old && grant != current);
    // Restore only the output subscription after a real channel loss. A
    // grant is connection-scoped even while the process remains the same.
    first.connect().await.unwrap().disconnect();
    while a.next().await["kind"] != "reconnecting" {}
    let after_loss = a.snapshot().await;
    assert_eq!(after_loss["gap"], false);
    let next = &after_loss["writer"]["grant"];
    assert!(!next.is_null() && *next != grant);
    call("terminal_write",json!({"projectPath":alias,"ptyId":id,"grant":next,"data":"printf 'REJOINED:%s\\n' \"$$\"\r"})).await.unwrap();
    a.output_until(&format!("REJOINED:{pid}")).await;
    call(
        "terminal_unsubscribe",
        json!({"projectPath":alias,"subscription":a.subscription}),
    )
    .await
    .unwrap();
    drop(a);
    // Starve a local positioned consumer of byte credit while a real PTY
    // produces more than its entire detached tail. The active local stream
    // must retain every output byte, not switch to the bounded replay path.
    let channel = first.connect().await.unwrap();
    let raw = svode_client::terminal::Terminals(first.as_ref(), channel.hello().instance_id)
        .decode(id.as_str().unwrap())
        .unwrap();
    // Same project and raw PTY are insufficient: a previous instance's
    // opaque handle cannot subscribe to or control this live process.
    let old_instance = crate::runtime::copy_address::related_key(
        &first.address,
        &format!("terminal:{}", uuid::Uuid::new_v4()),
        &raw,
    );
    assert!(
        attach(&routes, "first", &alias, &json!(old_instance), 0)
            .await
            .is_err()
    );
    assert!(
        call(
            "terminal_kill",
            json!({"projectPath":alias,"ptyId":old_instance})
        )
        .await
        .is_err()
    );
    assert!(
        call("terminal_kill", json!({"projectPath":alias,"ptyId":raw}))
            .await
            .is_err()
    );
    let target = RequestAddress::Project {
        project: first.address.clone(),
    };
    let mut slow = channel
        .follow(target, Capability::Terminals, raw, None)
        .await
        .unwrap();
    let PositionedItem::Snapshot { value, .. } = slow.next().await.unwrap().unwrap() else {
        panic!("local snapshot")
    };
    let slow_grant = value["writer"]["grant"].clone();
    assert!(!slow_grant.is_null());
    let active_done = root.join("active.done");
    call("terminal_write",json!({"projectPath":alias,"ptyId":id,"grant":slow_grant,"data":format!("/bin/dd if=/dev/zero bs=65536 count=192 2>/dev/null | /usr/bin/tr '\\000' q; printf '\\nACTIVE_DONE\\n'; printf ok > '{}'\r",active_done.display())})).await.unwrap();
    marker(&active_done).await;
    let mut count = 0;
    tokio::time::timeout(Duration::from_secs(65), async {
        let mut ending = String::new();
        loop {
            let PositionedItem::Delta { value, .. } = slow.next().await.unwrap().unwrap() else {
                panic!("active local delivery must not fall back to replay")
            };
            if value["type"] == "output" {
                let bytes = value["data"].as_str().unwrap();
                count += bytes.bytes().filter(|ch| *ch == b'q').count();
                ending.push_str(bytes);
                if ending.contains("ACTIVE_DONE") {
                    break;
                }
                if ending.len() > 128 {
                    ending = ending[ending.len() - 128..].into();
                }
            }
        }
    })
    .await
    .unwrap_or_else(|error| panic!("active output stalled after {count} payload bytes: {error}"));
    assert_eq!(
        count,
        192 * 65536,
        "active output is not truncated by the detached tail limit"
    );
    drop(slow);
    drop(channel);
    // A pending managed shell is a catalogue row under the same owner;
    // it is absent from the generic panel and its accepted key is stable.
    let attempt = uuid::Uuid::new_v4();
    let pending_params = json!({"projectPath":alias,"spacePath":child,"title":"Pending fixture","attemptId":attempt,"cols":80,"rows":24});
    let pending = call("terminal_spawn_session", pending_params.clone())
        .await
        .unwrap();
    let checked = first
        .check_creation(
            "terminal_spawn_session",
            pending_params,
            OperationKey {
                instance_id: instance,
                key: attempt,
            },
        )
        .await
        .unwrap()["value"]
        .clone();
    assert_eq!(checked["ptyId"], pending["ptyId"]);
    let catalog = call("agent_sessions_list", json!({"projectPath":alias}))
        .await
        .unwrap();
    assert_eq!(catalog["pendingTerminals"][0]["ptyId"], pending["ptyId"]);
    assert_eq!(catalog["pendingTerminals"][0]["cwd"], json!(child));
    assert_eq!(catalog["terminalInstanceId"], json!(instance));
    assert_eq!(
        call("terminal_list", json!({"projectPath":alias}))
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        wrong("agent_sessions_list", json!({"projectPath":other}))
            .await
            .unwrap()["pendingTerminals"],
        json!([])
    );
    assert!(
        call(
            "terminal_register_agent_session",
            json!({"projectPath":alias,"ptyId":pending["ptyId"],"agentSessionId":"not-issued"})
        )
        .await
        .is_err()
    );
    call(
        "terminal_kill",
        json!({"projectPath":alias,"ptyId":pending["ptyId"]}),
    )
    .await
    .unwrap();
    // Real native re-entry, then repeated re-entry, use the exact same PTY
    // handle in the selected alias and the canonical second window.
    let session = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let list = call("agent_sessions_list", json!({"projectPath":alias}))
                .await
                .unwrap();
            if let Some(row) = list["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["sourceSessionId"] == "resume-original")
            {
                break row["id"].clone();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    call(
        "git_close_version_groups",
        json!({"spacePaths":[alias, child],"left":null}),
    )
    .await
    .unwrap();
    let resumed = call(
        "agent_sessions_reenter",
        json!({"projectPath":alias,"sessionId":session}),
    )
    .await
    .unwrap();
    assert!(resumed["ptyId"].is_string(), "{resumed:?}");
    assert_eq!(resumed["cwd"], json!(child));
    let mut managed = attach(&routes, "first", &alias, &resumed["ptyId"], 0)
        .await
        .unwrap();
    let snapshot = managed.snapshot().await;
    let managed_grant = snapshot["writer"]["grant"].clone();
    let history = snapshot["chunks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|chunk| chunk["data"].as_str())
        .collect::<String>();
    if !history.contains("MANAGED_READY:") {
        managed.output_until("MANAGED_READY:").await;
    }
    let resumed_again = read(
        "agent_sessions_reenter",
        json!({"projectPath":actual,"sessionId":session}),
    )
    .await
    .unwrap();
    assert_eq!(resumed_again["ptyId"], resumed["ptyId"]);
    assert_eq!(resumed_again["mode"], "focused-managed-pty");
    assert_eq!(fs::read_to_string(&launches).unwrap().lines().count(), 1);
    let live = read("agent_sessions_list", json!({"projectPath":actual}))
        .await
        .unwrap();
    let live_row = live["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == session)
        .unwrap();
    assert_eq!(live_row["runtime"]["ptyId"], resumed["ptyId"]);
    assert_eq!(live_row["cwd"], json!(actual_child));
    read(
        "terminal_register_agent_session",
        json!({"projectPath":actual,"ptyId":resumed["ptyId"],"agentSessionId":session}),
    )
    .await
    .unwrap();
    assert!(
        wrong(
            "terminal_register_agent_session",
            json!({"projectPath":other,"ptyId":resumed["ptyId"],"agentSessionId":session})
        )
        .await
        .is_err()
    );
    call(
        "terminal_write",
        json!({"projectPath":alias,"ptyId":resumed["ptyId"],"grant":managed_grant,"data":"done\r"}),
    )
    .await
    .unwrap();
    managed.output_until("MANAGED_DONE").await;
    call(
        "terminal_kill",
        json!({"projectPath":alias,"ptyId":resumed["ptyId"]}),
    )
    .await
    .unwrap();
    // Rejoin the generic terminal after all clients quit. Trigger a burst
    // only after detaching; its bounded detached tail must indicate a gap.
    let mut restored = attach(&routes, "first", &alias, &id, 0).await.unwrap();
    let detached_grant = restored.snapshot().await["writer"]["grant"].clone();
    let before = restored.position;
    let detached_done = root.join("detached.done");
    call("terminal_write",json!({"projectPath":alias,"ptyId":id,"grant":detached_grant,"data":format!("sleep 1; /bin/dd if=/dev/zero bs=65536 count=48 2>/dev/null | /usr/bin/tr '\\000' z; printf '\\nDETACHED_DONE\\n'; printf ok > '{}'\r",detached_done.display())})).await.unwrap();
    // Retarget one exact window, close another, then invoke the actual
    // prepared client's all-window exit-detach path (no runtime Stop).
    routes
        .open_local_project(
            "first",
            routes.local_host(JoinOnly).await.unwrap(),
            other.clone(),
        )
        .await
        .unwrap();
    assert!(
        call("terminal_list", json!({"projectPath":alias}))
            .await
            .is_err()
    );
    routes.detach_window("reader");
    routes.begin_client_exit();
    routes.detach_local_home().await;
    drop(restored);
    drop(managed);
    drop(first);
    drop(reader);
    drop(different);
    drop(routes);
    marker(&detached_done).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(
        server.try_wait().unwrap().is_none(),
        "live PTY held the on-demand server after Quit"
    );
    let returned = RemoteRoutes::client_only(config);
    let source = returned
        .open_local_project(
            "return",
            returned.local_host(JoinOnly).await.unwrap(),
            alias.clone(),
        )
        .await
        .unwrap();
    let list = routed(
        &returned,
        "return",
        "terminal_list",
        json!({"projectPath":alias}),
    )
    .await
    .unwrap();
    assert_eq!(list[0]["ptyId"], id);
    assert_eq!(list[0]["instanceId"], json!(instance));
    assert_eq!(list[0]["cols"], 111);
    let mut view = attach(&returned, "return", &alias, &id, before)
        .await
        .unwrap();
    let snapshot = view.snapshot().await;
    assert_eq!(snapshot["gap"], true);
    assert!(
        snapshot["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|chunk| chunk["data"].as_str())
            .collect::<String>()
            .contains("DETACHED_DONE")
    );
    let grant = snapshot["writer"]["grant"].clone();
    assert!(!grant.is_null() && grant != detached_grant);
    assert!(
        routed(
            &returned,
            "return",
            "terminal_write",
            json!({"projectPath":alias,"ptyId":id,"grant":detached_grant,"data":"stale\r"})
        )
        .await
        .is_err()
    );
    routed(&returned,"return","terminal_write",json!({"projectPath":alias,"ptyId":id,"grant":grant,"data":"printf '\\nRETURN:%s\\n' \"$$\"\r"})).await.unwrap();
    view.output_until(&format!("RETURN:{pid}")).await;
    // Lifecycle is intentionally a Host channel control, not a project
    // registry operation. Query the retained admitted server directly.
    let stop = source.connect().await.unwrap();
    let status: LifecycleStatus = serde_json::from_value(
        stop.call(
            RequestAddress::Host,
            svode_protocol::routing::names::STATUS_OPERATION,
            Map::new(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        status
            .work
            .iter()
            .filter(
                |entry| matches!(&entry.work,Work::Operation{operation,..} if operation=="terminal")
            )
            .count(),
        2
    );
    // An explicit runtime Stop is separate and asks for confirmation.
    assert_eq!(
        stop.call(
            RequestAddress::Host,
            svode_protocol::routing::names::STOP_OPERATION,
            Map::new()
        )
        .await
        .unwrap()["outcome"],
        "needs_confirmation"
    );
    routed(
        &returned,
        "return",
        "terminal_write",
        json!({"projectPath":alias,"ptyId":id,"grant":grant,"data":"exit\r"}),
    )
    .await
    .unwrap();
    loop {
        let update = view.next().await;
        if update["value"]["type"] == "exit" {
            break;
        }
    }
    routed(
        &returned,
        "return",
        "terminal_kill",
        json!({"projectPath":alias,"ptyId":id}),
    )
    .await
    .unwrap();
    assert_eq!(
        routed(
            &returned,
            "return",
            "terminal_list",
            json!({"projectPath":alias})
        )
        .await
        .unwrap(),
        json!([])
    );
    let other_route = returned
        .open_local_project(
            "remaining",
            returned.local_host(JoinOnly).await.unwrap(),
            other.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        routed(
            &returned,
            "remaining",
            "terminal_list",
            json!({"projectPath":other})
        )
        .await
        .unwrap()[0]["ptyId"],
        other_id
    );
    routed(
        &returned,
        "remaining",
        "terminal_kill",
        json!({"projectPath":other,"ptyId":other_id}),
    )
    .await
    .unwrap();
    assert_eq!(
        stop.call(
            RequestAddress::Host,
            svode_protocol::routing::names::STOP_OPERATION,
            Map::new()
        )
        .await
        .unwrap()["outcome"],
        "stopping"
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(10), server.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    drop(other_route);
    drop(source);
}
