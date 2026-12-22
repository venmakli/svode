//! `svode-mcp` without arguments as a real process: the mode is chosen once
//! at session start. A managed Agent token or active local Svode server lease
//! commits the session to the OS-private server Agent endpoint with the launch
//! directory as caller context; otherwise the Project containing the launch
//! directory is served headless, and outside a Project the session still starts
//! and tool calls answer `PROJECT_UNAVAILABLE`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_svode-mcp");
const ROUTINE_CALLER_TOKEN: &str = "SVODE_MCP_ROUTINE_CALLER_TOKEN";
const MANAGED_AGENT_TOKEN: &str = "SVODE_MCP_MANAGED_AGENT_TOKEN";

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Project with a child Space and a plain folder, inside a directory that
/// is not a Project.
fn fixture() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().canonicalize().unwrap().join("project");
    write(
        &project.join(".svode/config.json"),
        &json!({ "name": "Project", "spaces": [{ "id": "child", "path": "child", "repo": null }] })
            .to_string(),
    );
    write(
        &project.join("notes.md"),
        "---\ntitle: Notes\n---\nNotes body\n",
    );
    write(&project.join("docs/guide.md"), "---\ntitle: Guide\n---\n");
    write(
        &project.join("child/.svode/config.json"),
        r#"{"name":"Child"}"#,
    );
    write(&project.join("child/README.md"), "---\ntitle: Child\n---\n");
    (temp, project)
}

fn call(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    })
}

fn method(id: u64, method: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": {} })
}

/// Runs one whole session without arguments against an isolated device config:
/// sends `requests`, closes stdin and returns the responses by id once the
/// process has exited.
fn session(cwd: &Path, env: &[(&str, &str)], requests: &[Value]) -> BTreeMap<u64, Value> {
    let isolated = tempfile::tempdir().unwrap();
    let home = isolated.path().canonicalize().unwrap();
    let config = home.join(".config");
    fs::create_dir_all(&config).unwrap();
    let mut base_env = vec![
        ("HOME", home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", config.to_str().unwrap()),
        ("USERPROFILE", home.to_str().unwrap()),
        ("APPDATA", config.to_str().unwrap()),
        ("LOCALAPPDATA", config.to_str().unwrap()),
        ("SVODE_PRODUCT_IDENTIFIER", "svode-mcp-auto-test"),
    ];
    base_env.extend_from_slice(env);
    session_with_args(cwd, &base_env, requests, &[])
}

fn session_with_args(
    cwd: &Path,
    env: &[(&str, &str)],
    requests: &[Value],
    args: &[&str],
) -> BTreeMap<u64, Value> {
    let mut child = Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env("SVODE_PRODUCT_IDENTIFIER", "app.svode.desktop.test")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove(ROUTINE_CALLER_TOKEN)
        .env_remove(MANAGED_AGENT_TOKEN)
        .env_remove("SVODE_MCP_PROJECT_PATH")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for request in requests {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let stdout = child.stdout.take().unwrap();
    let responses = std::thread::spawn(move || {
        BufReader::new(stdout)
            .lines()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
            .map(|response| (response["id"].as_u64().unwrap(), response))
            .collect::<BTreeMap<_, _>>()
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "svode-mcp did not exit");
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(status.success(), "{status}: {stderr}");
    responses.join().unwrap()
}

fn structured(response: &Value) -> &Value {
    assert_ne!(response["result"]["isError"], true, "{response}");
    &response["result"]["structuredContent"]
}

fn tool_names(response: &Value) -> Vec<&str> {
    response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect()
}

#[cfg(unix)]
#[test]
fn selected_server_refuses_unavailable_endpoint_without_headless_fallback() {
    let (temp, project) = fixture();
    let home = temp.path().join("home");
    fs::create_dir(&home).unwrap();
    let home = home.to_str().unwrap();
    let responses = session_with_args(
        &project,
        &[
            ("HOME", home),
            ("XDG_CONFIG_HOME", home),
            ("SVODE_PRODUCT_IDENTIFIER", "isolated-server"),
        ],
        &[
            method(1, "initialize"),
            method(2, "tools/list"),
            call(
                3,
                "write_page",
                json!({"path":"notes.md","content":"Must not write","sourceVersion":"stale"}),
            ),
        ],
        &["--app", "server"],
    );
    assert_eq!(
        responses[&1]["error"]["data"]["code"],
        "RUNTIME_UNAVAILABLE"
    );
    assert_eq!(
        responses[&2]["error"]["data"]["code"],
        "RUNTIME_UNAVAILABLE"
    );
    assert_eq!(
        responses[&3]["result"]["structuredContent"]["error"]["code"],
        "RUNTIME_UNAVAILABLE"
    );
    assert_eq!(
        fs::read_to_string(project.join("notes.md")).unwrap(),
        "---\ntitle: Notes\n---\nNotes body\n"
    );
}

#[test]
fn legacy_app_desktop_flag_is_refused() {
    let output = Command::new(BIN)
        .args(["--app", "desktop"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("INVALID_ARGS"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn without_server_the_session_serves_the_project_of_the_launch_directory() {
    let (_temp, project) = fixture();
    for (cwd, space) in [
        (project.join("child"), "child"),
        (project.join("docs"), "root"),
        (project.clone(), "root"),
    ] {
        let responses = session(
            &cwd,
            &[],
            &[
                method(1, "initialize"),
                method(2, "tools/list"),
                call(3, "get_project_info", json!({})),
                call(
                    4,
                    "read_page",
                    json!({ "path": "notes.md", "spaceId": "root" }),
                ),
            ],
        );
        assert_eq!(
            responses[&1]["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        let tools = tool_names(&responses[&2]);
        assert_eq!(tools.len(), 60);
        assert!(!tools.contains(&"run_routine"));
        let info = structured(&responses[&3]);
        assert_eq!(
            info["projectPath"],
            svode_core::system_path::user_facing_path(&project),
            "{cwd:?}"
        );
        assert_eq!(info["activeMcpSpaceId"], space, "{cwd:?}");
        assert_eq!(structured(&responses[&4])["page"]["body"], "Notes body\n");
    }
}

#[test]
fn outside_a_project_the_session_starts_and_tool_calls_answer_project_unavailable() {
    let (temp, _project) = fixture();
    let outside = temp.path();
    let responses = session(
        outside,
        &[],
        &[
            method(1, "initialize"),
            method(2, "tools/list"),
            call(3, "read_page", json!({ "path": "notes.md" })),
            method(4, "ping"),
        ],
    );
    assert_eq!(responses[&1]["result"]["serverInfo"]["name"], "svode");
    assert_eq!(tool_names(&responses[&2]).len(), 60);
    let refused = &responses[&3]["result"];
    assert_eq!(refused["isError"], true, "{refused}");
    let error = &refused["structuredContent"]["error"];
    assert_eq!(error["code"], "PROJECT_UNAVAILABLE");
    assert!(
        error["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("svode-mcp --project")),
        "{error}"
    );
    assert!(responses[&4]["result"].is_object());

    // A broken Project config is reported the same way, not as a crash.
    write(&outside.join(".svode/config.json"), "{");
    let responses = session(outside, &[], &[call(1, "list_pages", json!({}))]);
    assert_eq!(
        responses[&1]["result"]["structuredContent"]["error"]["code"],
        "INVALID_PROJECT_CONFIG"
    );
}

/// A session started outside any Project serves the Project-free tools and,
/// once it creates a Project, works with it in the same session (Stage 11
/// 05 «Сессия MCP после создания проекта»); a second creation keeps it.
#[test]
fn outside_a_project_the_session_works_with_the_project_it_creates() {
    let (temp, _project) = fixture();
    let outside = temp.path().canonicalize().unwrap();
    let home = outside.join("home");
    fs::create_dir_all(&home).unwrap();
    let config = home.join(".config");
    let acme = outside.join("acme");
    let other = outside.join("other");
    let responses = session(
        &outside,
        &[
            ("HOME", home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", config.to_str().unwrap()),
        ],
        &[
            call(1, "get_svode_guide", json!({})),
            call(2, "list_pages", json!({})),
            call(3, "create_project", json!({ "path": "acme" })),
            call(4, "create_project", json!({ "path": acme, "name": "Acme" })),
            call(5, "get_project_info", json!({})),
            call(
                6,
                "create_page",
                json!({ "parentPath": "", "title": "Kickoff", "content": "Quarterly kickoff agenda" }),
            ),
            call(
                7,
                "create_collection",
                json!({ "parentPath": "", "title": "Backlog", "columns": [{ "name": "Owner", "type": "text" }] }),
            ),
            call(8, "list_pages", json!({})),
            call(9, "create_project", json!({ "path": other })),
            call(10, "list_collections", json!({})),
        ],
    );
    assert!(structured(&responses[&1])["guide"].is_string());
    assert_eq!(
        responses[&2]["result"]["structuredContent"]["error"]["code"],
        "PROJECT_UNAVAILABLE"
    );
    assert_eq!(
        responses[&3]["result"]["structuredContent"]["error"]["code"],
        "INVALID_PATH"
    );
    let created = structured(&responses[&4]);
    assert_eq!(created["project"]["path"], acme.to_str().unwrap());
    assert_eq!(
        created["session"],
        json!({ "addressing": "session", "addressesCreatedProject": true })
    );
    assert_eq!(
        structured(&responses[&5])["projectPath"],
        svode_core::system_path::user_facing_path(&acme)
    );
    assert_eq!(structured(&responses[&6])["path"], "Kickoff.md");
    assert!(acme.join("Kickoff.md").is_file());
    assert_eq!(structured(&responses[&7])["collectionPath"], "Backlog");
    assert!(acme.join("Backlog/schema.yaml").is_file());
    let pages = structured(&responses[&8]).to_string();
    assert!(pages.contains("Kickoff.md"), "{pages}");

    // A second Project does not move the session.
    let kept = structured(&responses[&9]);
    assert_eq!(kept["session"]["addressesCreatedProject"], false);
    assert_eq!(kept["session"]["project"], acme.to_str().unwrap());
    assert!(
        kept["session"]["hint"]
            .as_str()
            .unwrap()
            .contains(&format!("svode --project {}", other.display())),
        "{kept}"
    );
    assert!(
        structured(&responses[&10]).to_string().contains("Backlog"),
        "the session still addresses the first project"
    );
    assert!(!other.join("Kickoff.md").exists());
}

#[cfg(unix)]
#[test]
fn an_unlocked_server_lease_starts_the_headless_session() {
    use std::sync::Arc;
    use svode_runtime::{identity::RuntimeHost, local::LocalOwner};

    let (temp, project) = fixture();
    let home = temp.path().canonicalize().unwrap().join("home");
    #[cfg(target_os = "macos")]
    let config = home.join("Library/Application Support/svode-unlocked-test");
    #[cfg(not(target_os = "macos"))]
    let config = home.join("svode-unlocked-test");
    fs::create_dir_all(&config).unwrap();
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    // Elect and immediately drop the owner so `.rt/d` exists on disk but is not held.
    let owner = LocalOwner::elect_for_test(&host).unwrap();
    drop(owner);
    let responses = session_with_args(
        &project,
        &[
            ("HOME", home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", home.to_str().unwrap()),
            ("SVODE_PRODUCT_IDENTIFIER", "svode-unlocked-test"),
        ],
        &[call(1, "get_project_info", json!({}))],
        &[],
    );
    assert_eq!(
        structured(&responses[&1])["projectPath"],
        svode_core::system_path::user_facing_path(&project)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn with_the_server_running_the_session_bridges_with_its_launch_directory() {
    use std::sync::{Arc, Mutex};
    use svode_runtime::{
        ChannelCapability, ChannelRegistry,
        identity::RuntimeHost,
        local::{AgentListener, LocalOwner, Placement},
    };

    let (_temp, project) = fixture();
    let cwd = project.join("child");
    let home_dir = tempfile::Builder::new()
        .prefix("sv-auto-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = home_dir.path().canonicalize().unwrap();
    #[cfg(target_os = "macos")]
    let config = home.join("Library/Application Support/auto-r2");
    #[cfg(not(target_os = "macos"))]
    let config = home.join("auto-r2");
    fs::create_dir_all(&config).unwrap();
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    let _owner = LocalOwner::elect_for_test(&host).unwrap();
    let mut listener = AgentListener::bind(host.clone(), Placement::Standalone)
        .await
        .unwrap();

    let observed_cwd = Arc::new(Mutex::new(None::<String>));
    let observed_cwd_server = Arc::clone(&observed_cwd);
    let machine_id = host.identity().machine.id;
    let project_for_server = project.clone();
    let server_task = tokio::spawn(async move {
        let accepted = listener.accept().await.unwrap();
        accepted
            .serve_contextual("server-build", move |context| {
                let observed = Arc::clone(&observed_cwd_server);
                let root = project_for_server.clone();
                async move {
                    *observed.lock().unwrap() = context.caller_cwd;
                    let group = ChannelCapability::bind_prepared_agent_tools(
                        |name| name == "read_page",
                        move |_name, _params, _address| async move {
                            Ok(json!({
                                "content": [{ "type": "text", "text": "server" }],
                                "structuredContent": { "servedBy": "server" }
                            }))
                        },
                    );
                    ChannelRegistry::new(group).with_agent_local_target(machine_id, Some(root))
                }
            })
            .await
            .unwrap();
    });

    let cwd_for_client = cwd.clone();
    let home_str = home.to_str().unwrap().to_owned();
    let responses = tokio::task::spawn_blocking(move || {
        session_with_args(
            &cwd_for_client,
            &[
                ("HOME", &home_str),
                ("XDG_CONFIG_HOME", &home_str),
                ("SVODE_PRODUCT_IDENTIFIER", "auto-r2"),
            ],
            &[
                method(1, "initialize"),
                method(2, "tools/list"),
                call(3, "read_page", json!({ "path": "notes.md" })),
            ],
            &[],
        )
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), server_task)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        responses[&1]["result"]["serverInfo"]["version"],
        "server-build"
    );
    assert_eq!(tool_names(&responses[&2]), ["read_page"]);
    assert_eq!(structured(&responses[&3])["servedBy"], "server");
    assert_eq!(
        observed_cwd.lock().unwrap().as_deref(),
        Some(cwd.to_str().unwrap())
    );

    // Managed Agent token commits to server bridge and refuses without fallback when unreachable.
    let home_str = home.to_str().unwrap().to_owned();
    let project_for_refusal = project.clone();
    let refused = tokio::task::spawn_blocking(move || {
        session_with_args(
            &project_for_refusal,
            &[
                ("HOME", &home_str),
                ("XDG_CONFIG_HOME", &home_str),
                ("SVODE_PRODUCT_IDENTIFIER", "auto-r2"),
                (MANAGED_AGENT_TOKEN, "unverified-token"),
            ],
            &[call(1, "read_page", json!({ "path": "notes.md" }))],
            &[],
        )
    })
    .await
    .unwrap();
    assert_eq!(refused[&1]["result"]["isError"], true);
    assert_eq!(
        refused[&1]["result"]["structuredContent"]["error"]["code"],
        "RUNTIME_UNAVAILABLE"
    );
}

#[test]
fn help_names_the_automatic_mode_next_to_the_explicit_ones() {
    let output = Command::new(BIN).arg("--help").output().unwrap();
    assert!(output.status.success());
    let usage = String::from_utf8(output.stdout).unwrap();
    for line in [
        "  svode-mcp\n      Automatic mode",
        "  svode-mcp --app server\n",
        "  svode-mcp --project <path> [--space <root|space-id>]\n",
    ] {
        assert!(usage.contains(line), "{usage}");
    }
    assert!(!usage.contains("--app desktop"), "{usage}");
}

#[cfg(unix)]
mod reconnect {
    use super::*;
    use std::sync::Arc;
    use svode_runtime::{
        ChannelCapability, ChannelRegistry,
        identity::RuntimeHost,
        local::{AgentListener, LocalOwner, Placement},
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio::time::timeout;

    async fn exercise(args: &[&str], token: Option<&str>, phase: Option<&str>) {
        let (_temp, project) = fixture();
        let dir = tempfile::Builder::new()
            .prefix("re-")
            .tempdir_in("/tmp")
            .unwrap();
        let home = dir.path().canonicalize().unwrap();
        #[cfg(target_os = "macos")]
        let config = home.join("Library/Application Support/test-r2");
        #[cfg(not(target_os = "macos"))]
        let config = home.join("test-r2");
        fs::create_dir_all(&config).unwrap();
        let journal = home.join(".svode/pending-install.json");
        if let Some(phase) = phase {
            write(
                &journal,
                &json!({"candidate":"desktop-new","previous":"desktop-old","phase":phase})
                    .to_string(),
            );
        }
        let serve = |tool: &'static str| {
            let project = project.clone();
            let config = config.clone();
            let managed = token.is_some();
            async move {
                let host = Arc::new(RuntimeHost::open(&config).unwrap());
                let owner = LocalOwner::elect_for_test(&host).unwrap();
                let machine = host.identity().machine.id;
                let mut listener = AgentListener::bind(host, Placement::Standalone)
                    .await
                    .unwrap();
                let seen = Arc::new(tokio::sync::Notify::new());
                let invoked = seen.clone();
                let task = tokio::spawn(async move {
                    let _owner = owner;
                    let client = listener.accept().await.unwrap();
                    client
                        .serve_contextual("server", move |context| async move {
                            if managed {
                                assert_eq!(context.managed_token.as_deref(), Some("bound"));
                            } else {
                                assert_eq!(
                                    context.caller_cwd.as_deref(),
                                    project.join("child").to_str()
                                );
                                assert_eq!(context.project_path.as_deref(), project.to_str());
                            }
                            let tools = ChannelCapability::bind_prepared_agent_tools(
                                |name| name == tool,
                                move |name, _, _| {
                                    let invoked = invoked.clone();
                                    async move {
                                        if name == "write_page" {
                                            invoked.notify_one();
                                            std::future::pending::<()>().await;
                                        }
                                        Ok(json!({"content":[{"type":"text","text":"read"}]}))
                                    }
                                },
                            );
                            ChannelRegistry::new(tools)
                                .with_agent_local_target(machine, Some(project))
                        })
                        .await
                        .unwrap();
                });
                (task, seen)
            }
        };
        let mut first = if phase.is_none() {
            Some(serve("write_page").await)
        } else {
            None
        };
        let mut command = tokio::process::Command::new(BIN);
        command
            .args(args)
            .current_dir(project.join("child"))
            .env("SVODE_PRODUCT_IDENTIFIER", "test-r2")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("SVODE_MCP_PROJECT_PATH", &project)
            .env_remove(ROUTINE_CALLER_TOKEN)
            .env_remove(MANAGED_AGENT_TOKEN)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        if let Some(key) = token {
            command.env(key, "bound");
        }
        let mut child = command.spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let mut send = async |message: Value| {
            input
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
        };
        let mut receive = async || {
            let line = timeout(Duration::from_secs(5), output.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        send(method(1, "initialize")).await;
        if phase.is_some() {
            assert!(
                timeout(Duration::from_millis(250), receive())
                    .await
                    .is_err()
            );
            first = Some(serve("write_page").await);
            fs::remove_file(journal).unwrap();
        }
        let (task, seen) = first.unwrap();
        let initialized = receive().await;
        assert_eq!(
            initialized["result"]["serverInfo"]["version"], "server",
            "{initialized}"
        );
        assert_eq!(
            initialized["result"]["capabilities"]["tools"]["listChanged"] == true,
            token.is_none()
        );
        send(call(2, "write_page", json!({}))).await;
        timeout(Duration::from_secs(5), seen.notified())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let lost = receive().await;
        assert_eq!(
            lost["result"]["structuredContent"]["error"]["code"], "OPERATION_OUTCOME_UNKNOWN",
            "{lost}"
        );
        send(method(3, "ping")).await;
        assert_eq!(
            receive().await["error"]["data"]["code"],
            "RUNTIME_UNAVAILABLE"
        );
        let (next, _) = serve("read_page").await;
        send(method(4, "tools/list")).await;
        if token.is_some() {
            assert_eq!(
                receive().await["error"]["data"]["code"],
                "RUNTIME_UNAVAILABLE"
            );
            next.abort();
        } else {
            assert_eq!(
                receive().await,
                json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"})
            );
            assert_eq!(tool_names(&receive().await), ["read_page"]);
            send(call(5, "read_page", json!({}))).await;
            assert_eq!(receive().await["result"]["content"][0]["text"], "read");
        }
        drop(input);
        assert!(child.wait().await.unwrap().success());
        if token.is_none() {
            next.await.unwrap();
        }
    }

    #[tokio::test]
    async fn external_agent_reconnects_without_replaying_a_write() {
        exercise(&[], None, None).await;
        exercise(&["--app", "server"], None, None).await;
    }

    #[tokio::test]
    async fn automatic_selection_waits_for_the_handoff_without_a_lease() {
        for phase in ["retiring", "booting"] {
            exercise(&[], None, Some(phase)).await;
        }
    }

    #[tokio::test]
    async fn neither_managed_origin_can_reconnect() {
        for token in [MANAGED_AGENT_TOKEN, ROUTINE_CALLER_TOKEN] {
            exercise(&[], Some(token), None).await;
        }
    }
}
