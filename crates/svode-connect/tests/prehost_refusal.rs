#![cfg(any(target_os = "macos", target_os = "linux"))]

#[path = "../../../fixtures/prehost_refusal.rs"]
mod fixture;

use fixture::{Fixture, PENDING, UNKNOWN};
use std::path::PathBuf;
use svode_connect::{BridgeProbe, Client, Machine};

fn assert_refused(machine: &Machine, expected: &str) {
    let client = Client::parse("codex").unwrap();
    let runtime = svode_connect::runtime_info(machine);
    assert_ne!(runtime.status, "installed");
    assert!(runtime.runtime.is_none());
    assert!(runtime.command.is_none());
    assert!(runtime.message.unwrap().contains(expected));

    // Even a stale bridge probe may not advertise a route or invoke the
    // active candidate's binary after detecting invalid local metadata.
    let bridge = BridgeProbe {
        protocol: "svode-agent-r2-generation-1".into(),
        agent: Some(svode_connect::AgentBridgeProbe {
            endpoint_reachable: true,
            error_code: None,
        }),
    };
    let status = svode_connect::status(machine, &[], Some(&bridge));
    assert_ne!(status.server.status, "installed");
    assert!(!status.doctor.ok);
    assert!(status.doctor.agent.is_none());
    assert!(!status.doctor.binary_exists);
    assert!(status.doctor.bridge_compatible.is_none());
    assert!(status.doctor.binary_path.is_empty());
    assert!(status.clients.iter().all(|client| client.version.is_none()));

    assert_eq!(
        svode_connect::connect(machine, client).unwrap_err().code,
        expected
    );
    assert_eq!(
        svode_connect::disconnect(machine, client).unwrap_err().code,
        expected
    );
    assert_eq!(
        svode_connect::remove_shared_skill(machine)
            .unwrap_err()
            .code,
        expected
    );
    let (changed, errors) = svode_connect::reconcile(machine);
    assert!(!changed);
    assert!(!errors.is_empty());
    assert!(errors.iter().all(|(_, error)| error.code == expected));
}

#[test]
fn retained_machine_cannot_authorize_candidate_or_mutate_after_local_state_changes() {
    for (prepare, expected) in [
        (Fixture::pending as fn(&Fixture), PENDING),
        (Fixture::invalid_selector, UNKNOWN),
        (Fixture::missing_record, UNKNOWN),
    ] {
        let fixture = Fixture::ordinary();
        let machine = Machine::at(fixture.home.clone());
        assert_eq!(svode_connect::runtime_info(&machine).status, "installed");

        prepare(&fixture);
        let before = fixture.snapshot();
        assert_refused(&machine, expected);
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn retained_machine_rechecks_actual_ambient_account_even_with_other_ordinary_home() {
    const EXPLICIT: &str = "SVODE_TEST_EXPLICIT_MACHINE_HOME";
    if let Some(explicit) = std::env::var_os(EXPLICIT) {
        let machine = Machine::at(PathBuf::from(explicit));
        let user = Machine::user().unwrap();
        assert_eq!(svode_connect::runtime_info(&machine).status, "installed");
        let home = std::env::var_os("HOME").unwrap();
        std::fs::create_dir(PathBuf::from(home).join(".svode/runtimes/incomplete")).unwrap();
        assert_refused(&machine, UNKNOWN);
        assert_refused(&user, UNKNOWN);
        assert_eq!(Machine::user().unwrap_err().code, UNKNOWN);
        return;
    }

    let explicit = Fixture::ordinary();
    let ambient = Fixture::ordinary();
    let explicit_before = explicit.snapshot();
    let mut ambient_expected = ambient.snapshot();
    // Compare the entire fixture with just the intended test evidence.
    ambient.missing_record();
    let expected = ambient.snapshot();
    std::fs::remove_dir(ambient.home.join(".svode/runtimes/incomplete")).unwrap();
    assert_eq!(ambient.snapshot(), ambient_expected);
    ambient_expected = expected;
    let output = ambient
        .command(std::env::current_exe().unwrap().to_str().unwrap())
        .args([
            "--exact",
            "retained_machine_rechecks_actual_ambient_account_even_with_other_ordinary_home",
            "--nocapture",
        ])
        .env(EXPLICIT, &explicit.home)
        .env(
            "SVODE_PREHOST_CANDIDATE_MARKER",
            ambient.root.join("candidate-probed"),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(ambient.snapshot(), ambient_expected);
    assert_eq!(explicit.snapshot(), explicit_before);
}
