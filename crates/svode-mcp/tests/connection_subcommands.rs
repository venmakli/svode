//! `svode-mcp install | remove | print-config | doctor` as entrypoints of the
//! shared connection manager, through the real binary in a temporary home.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use svode_install::{DesktopRuntime, Layout, prepare_immutable_desktop_ownership};

const BIN: &str = env!("CARGO_BIN_EXE_svode-mcp");

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("SVODE_PRODUCT_IDENTIFIER", "svode-test")
        .env_remove("SVODE_MCP_MANAGED_AGENT_TOKEN")
        .env_remove("SVODE_MCP_ROUTINE_CALLER_TOKEN")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// ~/.svode owned by an immutable desktop runtime whose `svode-mcp` answers
/// the server Agent bridge protocol like the real one.
fn install_runtime(home: &Path) {
    let binaries = home.join("Applications/Svode.app/Contents/MacOS");
    let payload = binaries.join("../Resources/plugins/svode");
    let protocol = svode_runtime::mcp::agent::protocol();
    fs::create_dir_all(&binaries).unwrap();
    for name in svode_install::RUNTIME_BINARIES {
        let path = binaries.join(name);
        svode_testkit::write_executable(&path, format!("#!/bin/sh\necho {protocol}\n")).unwrap();
    }
    fs::create_dir_all(payload.join(".claude-plugin")).unwrap();
    fs::create_dir_all(payload.join("skills/svode")).unwrap();
    fs::write(
        payload.join(".claude-plugin/plugin.json"),
        "{\"name\":\"svode\",\"version\":\"0.0.9\"}",
    )
    .unwrap();
    let desktop = DesktopRuntime {
        binaries: &binaries,
        payload: &payload,
        version: "0.0.9",
    };
    prepare_immutable_desktop_ownership(
        &Layout::at(home.join(".svode")),
        &desktop,
        &desktop.immutable_image_sha256().unwrap(),
    )
    .unwrap();
}

#[test]
fn install_connects_the_whole_client_and_remove_keeps_the_shared_skill() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();

    let refused = run(&home, &["install", "--client", "codex"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("RUNTIME_UNAVAILABLE"));

    install_runtime(&home);
    let output = run(&home, &["install", "--client", "codex"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["changed"], true);
    assert_eq!(result["status"]["complete"], true);
    assert!(home.join(".agents/skills/svode").is_symlink());
    let config = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(config.contains(home.join(".svode/bin/svode-mcp").to_str().unwrap()));

    let output = run(&home, &["remove", "--client", "codex"]);
    assert!(output.status.success());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"]["installed"], false);
    assert!(home.join(".agents/skills/svode").is_symlink());
    assert!(
        !fs::read_to_string(home.join(".codex/config.toml"))
            .unwrap()
            .contains("svode")
    );
}

#[test]
fn print_config_and_doctor_use_the_stable_launcher() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let doctor = run(&home, &["doctor"]);
    assert!(doctor.status.success());
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(report["ok"], false);

    install_runtime(&home);
    let launcher = home.join(".svode/bin/svode-mcp");
    let printed = run(&home, &["print-config", "--client", "codex"]);
    let printed = String::from_utf8(printed.stdout).unwrap();
    assert!(printed.contains(launcher.to_str().unwrap()), "{printed}");
    assert!(
        !printed.contains("SVODE_MCP_MANAGED =")
            && !printed.contains("[mcp_servers.svode.env]")
            && !printed.contains("--app")
    );
    let printed = run(&home, &["print-config", "--client", "claude-code"]);
    let printed = String::from_utf8(printed.stdout).unwrap();
    assert!(printed.starts_with("claude mcp add"), "{printed}");

    let doctor = run(&home, &["doctor"]);
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(report["command"], launcher.to_str().unwrap());
    assert_eq!(report["version"], "0.0.9");
    assert_eq!(
        report["bridgeProtocol"],
        svode_runtime::mcp::agent::protocol()
    );
    assert_eq!(report["bridgeCompatible"], true);
    assert_eq!(report["agent"]["endpointReachable"], false);
    assert_eq!(report["agent"]["errorCode"], "RUNTIME_UNAVAILABLE");
    assert!(
        report["binaryPath"]
            .as_str()
            .unwrap()
            .starts_with(home.join(".svode/runtimes").to_str().unwrap())
    );
}

#[test]
fn installed_server_uses_one_codex_profile_for_install_print_and_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let binaries = home.join("fixture/bin");
    fs::create_dir_all(&binaries).unwrap();
    let protocol = svode_runtime::mcp::agent::protocol();
    for name in svode_install::RUNTIME_BINARIES {
        svode_testkit::write_executable(
            binaries.join(name),
            format!("#!/bin/sh\ncase \"$*\" in\n  --version) echo '{name} 0.0.11';;\n  '--bridge-protocol --app server') echo '{protocol}';;\n  *) exit 1;;\nesac\n"),
        ).unwrap();
    }
    let payload = home.join("fixture/plugins/svode");
    fs::create_dir_all(payload.join(".claude-plugin")).unwrap();
    fs::create_dir_all(payload.join("skills/svode")).unwrap();
    fs::write(
        payload.join(".claude-plugin/plugin.json"),
        r#"{"name":"svode","version":"0.0.11"}"#,
    )
    .unwrap();
    fs::write(payload.join("skills/svode/SKILL.md"), "fixture").unwrap();
    let source = DesktopRuntime {
        binaries: &binaries,
        payload: &payload,
        version: "0.0.11",
    };
    svode_install::prepare_immutable_desktop_ownership(
        &Layout::at(home.join(".svode")),
        &source,
        &source.immutable_image_sha256().unwrap(),
    )
    .unwrap();
    for changed in [true, false] {
        let result = run(&home, &["install", "--client", "codex"]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let result: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(result["changed"], changed);
        assert_eq!(result["status"]["complete"], true);
    }
    let config = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    let manual = run(&home, &["print-config", "--client", "codex"]);
    assert!(manual.status.success());
    let manual = String::from_utf8(manual.stdout).unwrap();
    assert!(manual.contains("env_vars = [\"SVODE_MCP_MANAGED_AGENT_TOKEN\"]"));
    assert!(!manual.contains("SVODE_MCP_ROUTINE_CALLER_TOKEN"));
    assert!(!manual.contains("SVODE_MCP_MANAGED ="));
    assert!(config.starts_with(&manual));
    for args in [&["doctor"][..], &["doctor", "--app", "server"]] {
        let output = run(&home, args);
        assert!(output.status.success());
        let doctor: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(doctor["bridgeCompatible"], true);
        assert_eq!(doctor["bridgeProtocol"], protocol);
        assert_eq!(doctor["agent"]["endpointReachable"], false);
        assert_eq!(doctor["agent"]["errorCode"], "RUNTIME_UNAVAILABLE");
        assert!(!doctor["messages"].to_string().contains("headless"));
    }
    assert_eq!(
        fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
        config
    );
}

#[tokio::test]
async fn settings_and_doctor_report_the_same_refused_agent_origin() {
    use std::{path::PathBuf, sync::Arc, time::Duration};
    use svode_runtime::{
        ChannelRegistry,
        error::AppError,
        identity::RuntimeHost,
        local::{AgentListener, Placement},
        mcp::{
            McpOperations,
            host::{McpConfigState, McpHost},
        },
    };

    // Keep host discovery, shell and credential inputs in a child process.
    const CHILD: &str = "SVODE_TEST_MCP_REPORT";
    if std::env::var_os(CHILD).is_some() {
        struct Host(McpConfigState);
        impl McpHost for Host {
            fn mcp_config(&self) -> &McpConfigState {
                &self.0
            }
            fn mcp_project(&self, selected: Option<&str>) -> Result<Option<PathBuf>, AppError> {
                assert!(selected.is_none());
                Ok(None)
            }
            fn emit_mcp_changed(&self) {
                panic!("no configured clients");
            }
        }
        let host = Host(McpConfigState::for_server_agent_config(true));
        let doctor = host.mcp_run_doctor(None).await.unwrap();
        let status = host.mcp_get_status(None).await.unwrap();
        assert_eq!(
            serde_json::to_value(&doctor).unwrap(),
            serde_json::to_value(status.status.doctor).unwrap()
        );
        fs::write("settings-report.json", serde_json::to_vec(&doctor).unwrap()).unwrap();
        return;
    }

    let dir = tempfile::Builder::new()
        .prefix("sv-r2-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = dir.path().canonicalize().unwrap();
    #[cfg(target_os = "macos")]
    let config = home.join("Library/Application Support/test");
    #[cfg(not(target_os = "macos"))]
    let config = home.join("test");
    let runtime = Arc::new(RuntimeHost::open(&config).unwrap());
    let mut listener = AgentListener::bind(runtime, Placement::Standalone)
        .await
        .unwrap();
    let token = "private-fixture-unverified";
    let peer = async {
        for _ in 0..3 {
            listener
                .accept()
                .await
                .unwrap()
                .serve_contextual("test", |context| async move {
                    assert_eq!(context.managed_token.as_deref(), Some(token));
                    assert!(context.project_path.is_none() && context.caller_cwd.is_none());
                    ChannelRegistry::refused_agent_origin()
                })
                .await
                .unwrap();
        }
    };
    let calls = async {
        let mut settings = tokio::process::Command::new(std::env::current_exe().unwrap());
        settings.args([
            "--exact",
            "settings_and_doctor_report_the_same_refused_agent_origin",
        ]);
        let mut cli = tokio::process::Command::new(BIN);
        cli.args(["doctor", "--app", "server"]);
        for command in [&mut settings, &mut cli] {
            command
                .current_dir(&home)
                .env_clear()
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &home)
                .env("SVODE_PRODUCT_IDENTIFIER", "test")
                .env("SHELL", "/usr/bin/false")
                .env("PATH", "/usr/bin:/bin")
                .env("SVODE_MCP_MANAGED_AGENT_TOKEN", token)
                .env("SVODE_MCP_PROJECT_PATH", &home)
                .kill_on_drop(true);
        }
        let output = settings.env(CHILD, "1").output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        let expected: Value =
            serde_json::from_slice(&fs::read(home.join("settings-report.json")).unwrap()).unwrap();
        let output = cli.output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["agent"]["endpointReachable"], true);
        assert_eq!(
            report["agent"]["errorCode"],
            "AGENT_CALLER_ORIGIN_UNVERIFIED"
        );
        assert!(!report.to_string().contains(token));
        assert_eq!(report, expected);
    };
    tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(peer, calls) })
        .await
        .unwrap();
}
