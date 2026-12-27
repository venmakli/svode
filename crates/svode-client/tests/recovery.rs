use std::time::Duration;

use svode_client::recovery::{Access, ConnectionFailure, ConnectionPhase, Recovery, Wait};
use svode_protocol::RuntimeError;

#[test]
fn the_adapter_clock_drives_a_single_bounded_schedule() {
    let mut recovery = Recovery::default();
    let mut now = Duration::ZERO;
    for ms in [250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000] {
        assert!(recovery.check(now).is_ok());
        recovery.failed(ConnectionFailure::stopped_local(), now);
        recovery.lost(now);
        let delay = Duration::from_millis(ms);
        assert_eq!(recovery.wait(now), Wait::After(delay));
        now += delay;
        assert!(recovery.check(now - Duration::from_millis(1)).is_err());
    }
    assert_eq!(recovery.wait(now), Wait::Ready);
}

#[test]
fn a_late_close_and_retry_button_cannot_replace_authentication_or_selection() {
    for failure in [
        ConnectionFailure::transport(ConnectionPhase::NeedsLogin, "login".into()),
        ConnectionFailure::hydration(RuntimeError::AddressDenied),
    ] {
        let mut recovery = Recovery::default();
        let phase = failure.phase;
        recovery.failed(failure, Duration::ZERO);
        recovery.lost(Duration::MAX);
        recovery.retry_now(false);
        assert_eq!(recovery.wait(Duration::MAX), Wait::Explicit);
        assert_eq!(recovery.failure().unwrap().phase, phase);
    }
    let mut recovery = Recovery::default();
    recovery.failed(ConnectionFailure::stopped_local(), Duration::ZERO);
    recovery.retry_now(false);
    assert!(recovery.check(Duration::ZERO).is_err());
    recovery.retry_now(true);
    assert!(recovery.check(Duration::ZERO).is_ok());
}

#[test]
fn incompatible_peers_require_an_explicit_retry_after_update() {
    for (update_host, phase) in [
        (true, ConnectionPhase::UpdateHost),
        (false, ConnectionPhase::UpdateClient),
    ] {
        let mut recovery = Recovery::default();
        recovery.failed(
            RuntimeError::IncompatibleRuntime { update_host }.into(),
            Duration::ZERO,
        );
        assert_eq!(recovery.wait(Duration::MAX), Wait::Explicit);
        assert_eq!(recovery.failure().unwrap().phase, phase);
        recovery.retry_now(false);
        assert_eq!(recovery.wait(Duration::ZERO), Wait::Ready);
    }
}

#[test]
fn a_late_disconnect_does_not_make_a_removed_binding_resumable() {
    let mut removed = Access::default();
    assert!(removed.suspend(ConnectionPhase::MachineRemoved));
    assert!(!removed.suspend(ConnectionPhase::Disconnected));
    assert!(!removed.resume());
    assert!(removed.check().is_err());
}
