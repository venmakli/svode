#![cfg(any(target_os = "macos", target_os = "linux"))]

#[path = "../../../fixtures/prehost_refusal.rs"]
mod fixture;

use fixture::{Fixture, PENDING, UNKNOWN};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_svode");

fn json(fixture: &Fixture, args: &[&str], expected: i32) -> Value {
    let output = fixture
        .command(BIN)
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn direct_cli_refuses_prepared_and_unknown_before_any_effect() {
    for (prepare, expected) in [
        (Fixture::pending as fn(&Fixture), PENDING),
        (Fixture::unsealed_completion, UNKNOWN),
        (Fixture::retained_evidence, UNKNOWN),
    ] {
        let fixture = Fixture::ordinary();
        prepare(&fixture);
        let before = fixture.snapshot();

        for args in [
            &["project", "info"][..],
            &["project", "create", "../must-not-exist"],
            &["space", "list"],
            &["page", "list"],
            &["search", "Notes"],
            &["git", "access", "verify"],
            &["secret", "store", "use", "file"],
            &["storage", "status"],
            &[
                "storage",
                "s3",
                "connect",
                "--access-key",
                "KEY",
                "--secret-key",
                "SECRET",
            ],
            &["integration", "connect", "claude-code"],
            &["integration", "disconnect", "codex"],
            &["integration", "disconnect", "--shared-skill"],
            &["integration", "disconnect", "--all"],
            &["integration", "sync"],
            &["integration", "status"],
            &["doctor"],
        ] {
            let result = json(&fixture, args, 1);
            assert_eq!(result["schemaVersion"], 1);
            assert_eq!(result["ok"], false);
            assert_eq!(result["error"]["code"], expected, "{args:?}: {result}");
            assert_eq!(fixture.snapshot(), before, "{args:?}");
        }

        for args in [&["--help"][..], &["--version"], &["page", "--help"]] {
            assert!(
                fixture
                    .command(BIN)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
        let guide = json(&fixture, &["guide"], 0);
        assert_eq!(guide["ok"], true);
        assert!(guide["guide"].as_str().unwrap().contains("Svode"));
        assert!(guide["filesFirst"].is_string());
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn ordinary_direct_cli_diagnostics_are_passive_and_config_operations_work() {
    let fixture = Fixture::ordinary();
    // A local Git repository with an uncontactable local remote. A passive
    // access diagnostic reports no evidence; it does not verify/push.
    for args in [
        &["init", "-q"][..],
        &["remote", "add", "origin", "../absent-remote.git"],
    ] {
        let output = fixture.command("git").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let before = fixture.snapshot();
    let doctor = json(&fixture, &["doctor"], 0);
    assert_eq!(doctor["doctor"]["project"]["ok"], true);
    assert_eq!(doctor["doctor"]["spaces"][0]["index"]["present"], false);
    assert_eq!(
        doctor["doctor"]["spaces"][0]["repositoryAccess"]["status"],
        "unknown"
    );
    assert_eq!(
        doctor["doctor"]["spaces"][0]["repositoryAccess"]["reason"],
        "not_checked"
    );
    assert_eq!(fixture.snapshot(), before);

    let list = json(&fixture, &["space", "list"], 0);
    assert_eq!(list["spaces"][0]["repositoryAccess"]["status"], "unknown");
    assert_eq!(
        list["spaces"][0]["repositoryAccess"]["reason"],
        "not_checked"
    );
    assert_eq!(fixture.snapshot(), before);
    let status = json(&fixture, &["integration", "status"], 0);
    assert_eq!(status["runtime"]["status"], "installed");
    assert_eq!(status["runtime"]["version"], "0.0.9");
    assert_eq!(fixture.snapshot(), before);

    assert_eq!(json(&fixture, &["integration", "sync"], 0)["changed"], true);
    assert_eq!(
        json(&fixture, &["integration", "disconnect", "--all"], 0)["changed"],
        true
    );
    assert_eq!(
        json(&fixture, &["integration", "connect", "codex"], 0)["changed"],
        true
    );
}
