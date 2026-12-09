#![cfg(any(target_os = "macos", target_os = "linux"))]

#[path = "../../../fixtures/prehost_refusal.rs"]
mod fixture;

use fixture::{Fixture, PENDING, UNKNOWN};
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::process::Stdio;

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_svode-mcp");

#[test]
fn direct_mcp_refuses_every_mode_before_bridge_or_headless_effects() {
    for (prepare, expected) in [
        (Fixture::pending as fn(&Fixture), PENDING),
        (Fixture::unsealed_completion, UNKNOWN),
        (Fixture::retained_evidence, UNKNOWN),
    ] {
        let fixture = Fixture::ordinary();
        // A real loopback listener proves the automatic/explicit bridge
        // and doctor never even attempt a connection when blocked.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        fs::write(
            fixture.root.join("discovery.json"),
            json!({
                "host": "127.0.0.1",
                "port": listener.local_addr().unwrap().port(),
                "token": "fixture-token",
                "pid": std::process::id(),
                "version": "0.0.9",
                "bridgeProtocol": svode_mcp::MCP_BRIDGE_PROTOCOL,
            })
            .to_string(),
        )
        .unwrap();
        prepare(&fixture);
        let before = fixture.snapshot();
        for args in [
            &[][..],
            &["--app", "desktop"],
            &["--app", "server"],
            &["--project", "."],
            &["--space", "root", "--project", "."],
            &["install", "--client", "claude-code"],
            &["remove", "--client", "codex"],
            &["print-config", "--client", "codex"],
            &["doctor"],
            &["doctor", "--app", "server"],
        ] {
            let output = fixture
                .command(BIN)
                .args(args)
                .env(
                    "SVODE_PREHOST_CANDIDATE_MARKER",
                    fixture.root.join("candidate-probed"),
                )
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            assert!(output.stdout.is_empty(), "{args:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(expected),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            );
            assert_eq!(fixture.snapshot(), before, "{args:?}");
        }
        for args in [
            &["--help"][..],
            &["--version"],
            &["--bridge-protocol"],
            &["--bridge-protocol", "--app", "server"],
        ] {
            let output = fixture.command(BIN).args(args).output().unwrap();
            assert!(output.status.success(), "{args:?}");
            assert!(!output.stdout.is_empty(), "{args:?}");
        }
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn ordinary_direct_mcp_diagnostics_and_config_operations_keep_their_shape() {
    let fixture = Fixture::ordinary();
    let before = fixture.snapshot();
    let output = fixture
        .command(BIN)
        .args(["print-config", "--client", "codex"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let manual = String::from_utf8(output.stdout).unwrap();
    assert!(manual.contains(fixture.home.join(".svode/bin/svode-mcp").to_str().unwrap()));
    let output = fixture.command(BIN).arg("doctor").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["version"], "0.0.9");
    assert_eq!(report["bridgeCompatible"], true);
    let output = fixture
        .command(BIN)
        .args(["doctor", "--app", "server"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["bridgeCompatible"], false); // installed fixture speaks only the legacy wire
    assert_eq!(report["agent"]["endpointReachable"], false);
    assert_eq!(report["agent"]["errorCode"], "RUNTIME_UNAVAILABLE");
    assert!(!report["messages"].to_string().contains("headless"));
    assert_eq!(fixture.snapshot(), before);

    // Keep ordinary automatic and explicit headless modes usable without a
    // Desktop bridge: a real tools/list request is served and changes no
    // project files, index or device config.
    for args in [&[][..], &["--project", "."]] {
        let mut child = fixture
            .command(BIN)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            child.stdin.take().unwrap(),
            "{}",
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {},
            })
        )
        .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(answer["id"], 1);
        assert!(
            answer["result"]["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty())
        );
        assert_eq!(fixture.snapshot(), before);
    }

    let output = fixture
        .command(BIN)
        .args(["install", "--client", "codex"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["changed"], true);
    assert_eq!(result["status"]["complete"], true);

    let output = fixture
        .command(BIN)
        .args(["remove", "--client", "codex"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["changed"], true);
    assert_eq!(result["status"]["installed"], false);
}
