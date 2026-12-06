//! Native same-installation process owner, without a WebView or live user data.
use super::*;
use local::LocalHostIntent::JoinOnly;
use std::io::{Read, Write};
use std::net::TcpListener;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, StopOutcome,
    Supervisor, Work,
};
use svode_runtime::local::control::LocalControl;

// A separate invocation of the test executable is the declared HTTP App. No
// provider, interpreter, network service or real user credentials required.
#[test]
fn process_fixture_worker() {
    if std::env::var("SVODE_LOCAL_APP_FIXTURE").as_deref() != Ok("run") {
        return;
    }
    let port: u16 = std::env::var("FIXTURE_PORT").unwrap().parse().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let evidence = match std::env::var("FIXTURE_TOKEN").as_deref() {
        Ok("synthetic-a") => "A",
        Ok("synthetic-b") => "B",
        _ => panic!("the host did not resolve the exact App Variables"),
    };
    fs::write("environment.ok", evidence).unwrap();
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("starts.log")
            .unwrap(),
        "{}",
        std::process::id()
    )
    .unwrap();
    println!("fixture-app-ready");
    loop {
        if let Some(code) = fs::read_to_string("exit-requested")
            .ok()
            .and_then(|value| value.parse::<i32>().ok())
        {
            fs::remove_file("exit-requested").unwrap();
            eprintln!("fixture-app-exited");
            std::process::exit(code);
        }
        // A failing integration test removes the temporary owner. Its
        // independent fixture process must not linger after an assertion.
        if fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("heartbeat.log")
            .and_then(|mut file| writeln!(file, "tick"))
            .is_err()
        {
            return;
        }
        match listener.accept() {
            Ok((mut socket, _)) => {
                let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));
                let _ = socket.read(&mut [0u8; 1024]);
                let _ = socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("fixture listener: {error}"),
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn write_app(owner: &Path, port: u16) {
    fs::create_dir_all(owner).unwrap();
    let exe = std::env::current_exe().unwrap();
    let test_name = format!(
        "{}::process_fixture_worker",
        module_path!().split_once("::").unwrap().1
    );
    let setup = json!([
        "/bin/sh",
        "-c",
        "echo setup >> setups.log; echo fixture-setup"
    ]);
    let start = json!([exe, "--exact", test_name, "--nocapture"]);
    fs::write(
        owner.join("app.yaml"),
        format!(
            "runtime:\n  type: process\n  setup:\n    argv: {setup}\n  start:\n    argv: {start}\n  url: http://127.0.0.1:{port}\nenvironment:\n  SVODE_LOCAL_APP_FIXTURE: run\n  FIXTURE_PORT: \"{port}\"\n  FIXTURE_TOKEN: ${{TOKEN}}\n"
        ),
    )
    .unwrap();
}

fn lines(owner: &Path, file: &str) -> usize {
    fs::read_to_string(owner.join(file))
        .map(|value| value.lines().count())
        .unwrap_or(0)
}

fn pid(owner: &Path) -> u32 {
    fs::read_to_string(owner.join("starts.log"))
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .parse()
        .unwrap()
}

fn args(project: &Path, space_id: &str) -> Value {
    json!({"projectPath":project,"spaceId":space_id,"ownerPath":"app"})
}

async fn routed(
    routes: &RemoteRoutes,
    window: &str,
    operation: &str,
    params: Value,
) -> Result<Value, RuntimeError> {
    let route = routes.route_call(window, operation, &params)?.unwrap();
    route.call(operation, params, None).await
}

async fn control(routes: &RemoteRoutes, window: &str, params: &Value, action: &str) -> Value {
    let mut params = params.clone();
    params["action"] = json!(action);
    routed(routes, window, "app_process_control_host", params)
        .await
        .unwrap()
}

async fn phase(routes: &RemoteRoutes, window: &str, params: &Value, expected: &str) -> Value {
    let mut last = Value::Null;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            last = routed(routes, window, "app_process_status", params.clone())
                .await
                .unwrap();
            if last["phase"] == expected {
                return last.clone();
            }
            assert_ne!(last["phase"], "failed", "App launch failure: {last:?}");
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {expected}, last {last:?}"))
}

async fn continuing(owner: &Path) {
    let before = lines(owner, "heartbeat.log");
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(lines(owner, "heartbeat.log") > before);
}

async fn stopped(owner: &Path) {
    tokio::time::sleep(Duration::from_millis(200)).await;
    let before = lines(owner, "heartbeat.log");
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(lines(owner, "heartbeat.log"), before);
}

async fn set_token(routes: &RemoteRoutes, window: &str, project: &Path, child: &str, value: &str) {
    let scope = json!({"projectPath":project,"spaceId":child});
    let owner = json!({"scope":"space","id":child});
    let catalog = routed(routes, window, "get_app_variables", json!({"scope":scope}))
        .await
        .unwrap();
    let revision = catalog["owners"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["owner"] == owner)
        .unwrap()["revision"]
        .clone();
    let changed = routed(
        routes,
        window,
        "upsert_app_variable",
        json!({"input":{
            "scope":scope,"source":{"owner":owner,"name":"TOKEN"},
            "kind":"variable","mode":"local","operation":"create",
            "value":value,"revision":revision
        }}),
    )
    .await
    .unwrap();
    assert_eq!(changed["effects"], json!([]));
}

fn process_facts(response: &Value) {
    // Endpoint/source authorization belongs to 7.4c.4. The process
    // projection itself exposes no endpoint, owner path or resolved values;
    // the existing bounded child logs remain part of the process facts.
    assert!(response.get("viewportUrl").is_none());
    assert!(response.get("browserUrl").is_none());
    assert!(response.get("ownerDirectory").is_none());
    assert!(response.get("capabilityToken").is_none());
    assert!(!response.to_string().contains("synthetic-a"));
    assert!(!response.to_string().contains("synthetic-b"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_process_apps_share_host_owner_across_client_detach() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(100), exercise(binary))
        .await
        .expect("prepared local process lifecycle fixture");
}

async fn exercise(binary: PathBuf) {
    use svode_runtime::signals::SignalScope;
    let fixture = tempfile::Builder::new()
        .prefix("sv-app-owner-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let home = root.join("home");
    #[cfg(target_os = "macos")]
    let config = home.join("Library/Application Support/svode-test");
    #[cfg(target_os = "linux")]
    let config = home.join("config/svode-test");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        home.join(".gitconfig"),
        "[user]\nname = App Fixture\nemail = app@example.invalid\n",
    )
    .unwrap();
    let a = root.join("A");
    let alias = root.join("alias-A");
    let b = root.join("B");
    let ports = [0, 0].map(|port| TcpListener::bind(("127.0.0.1", port)).unwrap());
    let [port_a, port_b] = ports
        .each_ref()
        .map(|listener| listener.local_addr().unwrap().port());
    assert_ne!(port_a, port_b);
    drop(ports);
    let make = |project: &Path, port| {
        scaffold::scaffold(project, "Same", "", "", scaffold::Storage::Own).unwrap();
        let child = project.join("notes");
        scaffold::scaffold(&child, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
        let id = scaffold::connect_child(project, "notes", "Notes", "", None)
            .unwrap()
            .id;
        write_app(&child.join("app"), port);
        // A valid URL-only declaration must not become a managed process.
        fs::create_dir_all(child.join("url")).unwrap();
        fs::write(
            child.join("url/app.yaml"),
            "runtime:\n  type: url\n  url: https://example.invalid\n",
        )
        .unwrap();
        id
    };
    let child_id = make(&a, port_a);
    make(&b, port_b);
    // Deliberately identical portable child id; only the physical copy route
    // chooses which declaration/environment/process the host will use.
    fs::copy(a.join(".svode/config.json"), b.join(".svode/config.json")).unwrap();
    for project in [&a, &b] {
        for commands in [
            vec!["init", "-q"],
            vec!["config", "user.name", "App Fixture"],
            vec!["config", "user.email", "app@example.invalid"],
            vec!["add", "."],
            vec!["commit", "-qm", "Fixture"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(project)
                    .args(commands)
                    .env("HOME", &home)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
    symlink(&a, &alias).unwrap();
    registry::add(&config, "copy-a", alias.to_str().unwrap()).unwrap();
    registry::add(&config, "copy-b", b.to_str().unwrap()).unwrap();
    let owner_a = a.join("notes/app");
    let owner_b = b.join("notes/app");
    let startup = svode_runtime::local::lock_startup(&config).await.unwrap();
    fs::write(
        startup.directory().join("demand.json"),
        serde_json::to_vec(&json!({
            "paths":[], "guarantees": Guarantees {
                mode: RuntimeMode::OnDemand, supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown, boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager, action: OwnerAction::ConfigureSupervisor,
            }
        }))
        .unwrap(),
    )
    .unwrap();
    drop(startup);
    let mut server = Command::new(binary)
        .arg("--serve-on-demand")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let routes = RemoteRoutes::client_only(config.clone());
    let host = tokio::time::timeout(Duration::from_secs(10), async {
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
            a.clone(),
        )
        .await
        .unwrap();
    let second = routes
        .open_local_project(
            "second",
            routes.local_host(JoinOnly).await.unwrap(),
            b.clone(),
        )
        .await
        .unwrap();
    assert!(first.is_prepared_local() && reader.is_prepared_local() && second.is_prepared_local());
    assert_eq!(first.address, reader.address);
    assert_ne!(first.address, second.address);
    let instance = first.connect(None).await.unwrap().hello().instance_id;
    assert_eq!(
        instance,
        second.connect(None).await.unwrap().hello().instance_id
    );
    let a_args = args(&alias, &child_id);
    let reader_args = args(&a, &child_id);
    let b_args = args(&b, &child_id);
    // Read/status, wrong window/child/owner, non-process and old mixed local
    // capability have no hidden process effect and no embedded fallback.
    assert_eq!(
        routed(&routes, "first", "app_manifest_metadata", a_args.clone())
            .await
            .unwrap()["status"],
        "metadata"
    );
    assert_eq!(
        routed(&routes, "first", "app_process_status", a_args.clone())
            .await
            .unwrap()["phase"],
        "not_running"
    );
    assert!(matches!(
        routes.route_call("second", "app_process_open_host", &a_args),
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        routes.route_call("unbound", "app_process_open_host", &a_args),
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        routed(&routes, "first", "app_manifest_inspect", a_args.clone()).await,
        Err(RuntimeError::CapabilityUnavailable)
    ));
    for invalid in [
        json!({"projectPath":alias,"spaceId":"wrong-id","ownerPath":"app"}),
        json!({"projectPath":alias,"spaceId":null,"ownerPath":"notes/app"}),
        json!({"projectPath":alias,"spaceId":child_id,"ownerPath":"../app"}),
        json!({"projectPath":alias,"spaceId":child_id,"ownerPath":"url"}),
    ] {
        assert!(
            routed(&routes, "first", "app_process_open_host", invalid)
                .await
                .is_err()
        );
    }
    assert_eq!(lines(&owner_a, "starts.log"), 0);
    let blocked = routed(&routes, "first", "app_process_open_host", a_args.clone())
        .await
        .unwrap();
    assert_eq!(blocked["reason"], "missing_app_variables");
    assert_eq!(blocked["missingVariables"][0]["referenceName"], "TOKEN");
    process_facts(&blocked);
    assert_eq!(lines(&owner_a, "setups.log"), 0);
    set_token(&routes, "first", &alias, &child_id, "synthetic-a").await;
    set_token(&routes, "second", &b, &child_id, "synthetic-b").await;

    let (send, mut notices) = tokio::sync::mpsc::unbounded_channel();
    let relay = tokio::spawn({
        let first = first.clone();
        async move {
            first
                .relay_signals(|value| {
                    let _ = send.send(value);
                })
                .await;
        }
    });
    first
        .set_interest(
            SignalScope::Project {
                project: first.root_key(),
            },
            true,
        )
        .await
        .unwrap();
    let (send_b, mut notices_b) = tokio::sync::mpsc::unbounded_channel();
    let relay_b = tokio::spawn({
        let second = second.clone();
        async move {
            second
                .relay_signals(|value| {
                    let _ = send_b.send(value);
                })
                .await;
        }
    });
    second
        .set_interest(
            SignalScope::Project {
                project: second.root_key(),
            },
            true,
        )
        .await
        .unwrap();
    // Two simultaneous open intents through alias and canonical windows
    // reach one host owner, so setup and the process execute exactly once.
    let first_client = first.connect(None).await.unwrap();
    let key = first_client.operation_key();
    let target = first.project_target();
    let (one, two) = tokio::join!(
        first_client.call_keyed(
            target.clone(),
            "app_process_open_host",
            Map::from_iter([
                ("spaceId".into(), json!(child_id)),
                ("ownerPath".into(), json!("app"))
            ]),
            key
        ),
        routed(
            &routes,
            "reader",
            "app_process_open_host",
            reader_args.clone()
        )
    );
    let accepted = one.unwrap();
    for reply in [&accepted, &two.unwrap()] {
        process_facts(reply);
        assert_eq!(reply["status"], "process");
    }
    let ready = phase(&routes, "reader", &reader_args, "ready").await;
    assert_eq!(ready["managed"], true);
    assert!(
        ready["logs"]["stdout"]
            .as_str()
            .unwrap()
            .contains("fixture-setup")
    );
    process_facts(&ready);
    assert_eq!(
        fs::read_to_string(owner_a.join("environment.ok")).unwrap(),
        "A"
    );
    assert_eq!(lines(&owner_a, "starts.log"), 1);
    assert_eq!(lines(&owner_a, "setups.log"), 1);
    assert_eq!(lines(&owner_b, "starts.log"), 0);
    let pid_a = pid(&owner_a);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notice = notices.recv().await.unwrap();
            if notice["name"] == "app-process:changed" {
                assert_eq!(notice["payload"]["projectPath"], json!(alias));
                assert_eq!(
                    notice["payload"]["ownerDirectory"],
                    json!(alias.join("notes/app"))
                );
                break;
            }
        }
    })
    .await
    .expect("exact alias-qualified process signal");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                if notices_b.recv().await.unwrap()["name"] == "app-process:changed" {
                    break;
                }
            }
        })
        .await
        .is_err(),
        "another physical copy must not receive A's process invalidation"
    );
    routed(&routes, "second", "app_process_open_host", b_args.clone())
        .await
        .unwrap();
    phase(&routes, "second", &b_args, "ready").await;
    assert_eq!(
        fs::read_to_string(owner_b.join("environment.ok")).unwrap(),
        "B"
    );
    let pid_b = pid(&owner_b);
    assert_ne!(pid_a, pid_b);
    let lifecycle = LocalControl::new(config.clone(), "app-fixture");
    let live = lifecycle.status().await.unwrap().unwrap();
    assert_eq!(live.instance_id, instance);
    assert_eq!(live.work.len(), 2, "only one hold per live owner");
    for route in [&first, &second] {
        assert!(live.work.iter().any(|item| matches!(&item.work,Work::Operation{operation,address}
            if operation=="app_process: notes/app" && address==&RequestAddress::Space{project:route.address.clone(),space_id:Some(child_id.clone())})));
    }

    // Retarget the first window, then drop all renderer routes and their
    // channels (native stand-in for full Client Only Desktop detach/Quit).
    routes
        .open_local_project(
            "first",
            routes.local_host(JoinOnly).await.unwrap(),
            b.clone(),
        )
        .await
        .unwrap();
    assert!(
        first
            .call("app_process_open_host", a_args.clone(), None)
            .await
            .is_err()
    );
    assert!(routes.release_project("copy-a"));
    assert!(routes.release_project("copy-b"));
    relay.abort();
    relay_b.abort();
    drop((first, reader, second, first_client, routes));
    tokio::time::sleep(Duration::from_millis(3400)).await;
    assert!(
        server.try_wait().unwrap().is_none(),
        "active Apps keep on-demand host alive without clients"
    );
    continuing(&owner_a).await;
    continuing(&owner_b).await;
    let returned = RemoteRoutes::client_only(config.clone());
    let route = returned
        .open_local_project(
            "main",
            returned.local_host(JoinOnly).await.unwrap(),
            alias.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        route.connect(None).await.unwrap().hello().instance_id,
        instance
    );
    assert_eq!(
        routed(&returned, "main", "app_process_open_host", a_args.clone())
            .await
            .unwrap()["phase"],
        "ready"
    );
    assert_eq!(pid(&owner_a), pid_a);
    assert_eq!(pid(&owner_b), pid_b);
    assert_eq!(lines(&owner_a, "starts.log"), 1);
    assert_eq!(lines(&owner_a, "setups.log"), 1);

    // The accepted open operation survives a lost reply on the same host
    // instance. The recovered result is from its keyed journal, not a replay.
    assert!(
        matches!(route.connect(None).await.unwrap().operation_outcome(target, "app_process_open_host", key).await.unwrap(),
        svode_runtime::channel::OperationOutcome::Completed { value } if value == accepted)
    );

    // Restart/rerun remain explicit; Retry on a live App reuses its process.
    assert_eq!(
        control(&returned, "main", &a_args, "retry").await["phase"],
        "ready"
    );
    assert_eq!(pid(&owner_a), pid_a);
    control(&returned, "main", &a_args, "restart").await;
    phase(&returned, "main", &a_args, "ready").await;
    assert_ne!(pid(&owner_a), pid_a);
    assert_eq!(lines(&owner_a, "starts.log"), 2);
    assert_eq!(lines(&owner_a, "setups.log"), 1);
    control(&returned, "main", &a_args, "rerun_setup").await;
    phase(&returned, "main", &a_args, "ready").await;
    assert_eq!(lines(&owner_a, "starts.log"), 3);
    assert_eq!(lines(&owner_a, "setups.log"), 2);

    // Real child exit, then opening again reports the same terminal snapshot
    // and logs. Only explicit Retry may execute another attempt.
    fs::write(owner_a.join("exit-requested"), "0").unwrap();
    let exited = phase(&returned, "main", &a_args, "exited").await;
    assert_eq!(exited["reason"], "process_exited");
    assert!(
        exited["logs"]["stderr"]
            .as_str()
            .unwrap()
            .contains("fixture-app-exited")
    );
    assert_eq!(
        routed(&returned, "main", "app_process_open_host", a_args.clone())
            .await
            .unwrap()["phase"],
        "exited"
    );
    assert_eq!(lines(&owner_a, "starts.log"), 3);
    stopped(&owner_a).await;
    assert_eq!(lifecycle.status().await.unwrap().unwrap().work.len(), 1);
    // Exact unreadable local Variables are a typed blocker; restoring them
    // and explicitly retrying lets the same owner recover.
    let variable_file = a.join("notes/.svode/local.json");
    let old_variables = fs::read(&variable_file).unwrap();
    fs::write(&variable_file, "{").unwrap();
    let broken = control(&returned, "main", &a_args, "retry").await;
    assert_eq!(broken["status"], "blocked");
    assert_eq!(broken["reason"], "unreadable_app_variables");
    assert_eq!(broken["variablesProblem"]["owner"]["scope"], "space");
    assert_eq!(broken["variablesProblem"]["owner"]["id"], child_id);
    assert!(broken["variablesProblem"]["file"].is_null());
    process_facts(&broken);
    assert_eq!(lines(&owner_a, "starts.log"), 3);
    fs::write(&variable_file, old_variables).unwrap();
    control(&returned, "main", &a_args, "retry").await;
    phase(&returned, "main", &a_args, "ready").await;
    assert_eq!(lines(&owner_a, "starts.log"), 4);
    // A nonzero actual exit has its existing failure reason, not the
    // successful-process-exit phase. Neither is an automatic Retry.
    fs::write(owner_a.join("exit-requested"), "17").unwrap();
    let failed = phase(&returned, "main", &a_args, "failed").await;
    assert_eq!(failed["reason"], "start_exit_non_zero");
    assert_eq!(
        routed(&returned, "main", "app_process_open_host", a_args.clone())
            .await
            .unwrap()["phase"],
        "failed"
    );
    stopped(&owner_a).await;
    assert_eq!(lines(&owner_a, "starts.log"), 4);
    control(&returned, "main", &a_args, "retry").await;
    phase(&returned, "main", &a_args, "ready").await;
    assert_eq!(lines(&owner_a, "starts.log"), 5);
    assert_eq!(
        control(&returned, "main", &a_args, "stop").await["phase"],
        "stopped"
    );
    assert_eq!(
        routed(&returned, "main", "app_process_open_host", a_args.clone())
            .await
            .unwrap()["phase"],
        "stopped"
    );
    stopped(&owner_a).await;
    assert_eq!(lines(&owner_a, "starts.log"), 5);
    continuing(&owner_b).await;
    assert_eq!(pid(&owner_b), pid_b);
    // Declaration invalidation still retires a hidden managed child. Its
    // old process cannot outlive an invalid owner or silently launch again.
    let manifest = owner_b.join("app.yaml");
    let declaration = fs::read(&manifest).unwrap();
    fs::remove_file(&manifest).unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if lifecycle.status().await.unwrap().unwrap().work.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
    })
    .await
    .expect("invalid hidden App releases actual child work");
    stopped(&owner_b).await;
    assert_eq!(lines(&owner_b, "starts.log"), 1);
    fs::write(manifest, declaration).unwrap();
    let returned_b = returned
        .open_local_project(
            "other",
            returned.local_host(JoinOnly).await.unwrap(),
            b.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        routed(&returned, "other", "app_process_status", b_args.clone())
            .await
            .unwrap()["phase"],
        "not_running"
    );
    routed(&returned, "other", "app_process_open_host", b_args.clone())
        .await
        .unwrap();
    phase(&returned, "other", &b_args, "ready").await;
    assert_eq!(lines(&owner_b, "starts.log"), 2);
    assert_ne!(pid(&owner_b), pid_b);
    // The server's real Stop (unlike closing the Desktop) reports and then
    // stops exactly the remaining hidden App process.
    returned.release_project("copy-a");
    returned.release_project("copy-b");
    drop((route, returned_b, returned));
    let machines = RemoteRoutes::client_only(config.clone());
    let report = crate::ssh::machines::prepared_local_status(&machines).await;
    assert!(!report.connected, "the observation did not retain a client");
    let status = report
        .lifecycle
        .expect("the surviving App is reported by its host");
    assert_eq!(status.work.len(), 1);
    assert_eq!(status.instance_id, instance);
    assert!(
        matches!(&status.work[0].work,Work::Operation{operation,address:RequestAddress::Space{project,space_id}}
        if operation=="app_process: notes/app" && project.project_id=="copy-b" && space_id.as_deref()==Some(child_id.as_str()))
    );
    let stale =
        crate::ssh::machines::prepared_local_stop(&machines, instance, "stale-confirmation".into())
            .await
            .unwrap();
    assert!(
        matches!(stale, StopOutcome::NeedsConfirmation { status: current } if current == status)
    );
    continuing(&owner_b).await;
    assert_eq!(
        crate::ssh::machines::prepared_local_stop(&machines, instance, status.confirmation)
            .await
            .unwrap(),
        StopOutcome::Stopping
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(8), server.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    stopped(&owner_b).await;
    assert!(std::net::TcpStream::connect(("127.0.0.1", port_b)).is_err());
}
