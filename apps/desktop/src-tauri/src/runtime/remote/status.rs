use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use svode_protocol::{Rejection, RuntimeError};
use svode_runtime::channel::ChannelError;
use tokio::time::Instant;

use super::RemoteProject;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ConnectionPhase {
    #[default]
    Connecting,
    Connected,
    Reconnecting,
    Restarted,
    Rejected,
    NeedsLogin,
    HostUnavailable,
    RuntimeStopped,
    Stopping,
    Disconnected,
    MachineRemoved,
    MachineChanged,
    ProjectUnavailable,
    MissingCapability,
    UpdateHost,
    UpdateClient,
}

impl From<RuntimeError> for ConnectionPhase {
    fn from(error: RuntimeError) -> Self {
        match error {
            RuntimeError::AddressDenied => Self::Rejected,
            RuntimeError::CapabilityUnavailable => Self::MissingCapability,
            RuntimeError::IncompatibleRuntime { update_host: true } => Self::UpdateHost,
            RuntimeError::IncompatibleRuntime { update_host: false } => Self::UpdateClient,
            _ => Self::Reconnecting,
        }
    }
}

/// Client-side SSH evidence is not a new RuntimeError on the R2 wire.
#[derive(Clone, Debug)]
pub(crate) struct ConnectionFailure {
    pub(crate) error: RuntimeError,
    pub(crate) phase: ConnectionPhase,
    pub(crate) diagnostic: Option<String>,
}

impl ConnectionFailure {
    pub(crate) fn ssh(phase: ConnectionPhase, diagnostic: String) -> Self {
        Self {
            error: RuntimeError::RuntimeUnavailable,
            phase,
            diagnostic: Some(diagnostic),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) fn stopped_local() -> Self {
        Self {
            error: RuntimeError::RuntimeUnavailable,
            phase: ConnectionPhase::RuntimeStopped,
            diagnostic: None,
        }
    }

    pub(super) fn machine_changed() -> Self {
        Self {
            error: RuntimeError::AddressDenied,
            phase: ConnectionPhase::MachineChanged,
            diagnostic: None,
        }
    }

    pub(super) fn hydration(error: RuntimeError) -> Self {
        if matches!(error, RuntimeError::AddressDenied) {
            // The handshake was authenticated, but the runtime does not
            // currently admit the saved project. Don't silently select it
            // (which can add a project to the host service).
            return Self {
                error,
                phase: ConnectionPhase::ProjectUnavailable,
                diagnostic: None,
            };
        }
        error.into()
    }

    fn automatic_retry(&self) -> bool {
        matches!(
            self.phase,
            ConnectionPhase::Reconnecting
                | ConnectionPhase::HostUnavailable
                | ConnectionPhase::RuntimeStopped
        )
    }
}

impl From<RuntimeError> for ConnectionFailure {
    fn from(error: RuntimeError) -> Self {
        Self {
            phase: error.clone().into(),
            error,
            diagnostic: None,
        }
    }
}

impl From<ChannelError> for ConnectionFailure {
    fn from(error: ChannelError) -> Self {
        if matches!(
            error,
            ChannelError::Rejected(Rejection::MachineChanged { .. })
        ) {
            return Self::machine_changed();
        }
        super::external_channel_open_error(error).into()
    }
}

const MIN_PAUSE: Duration = Duration::from_millis(250);
const MAX_PAUSE: Duration = Duration::from_secs(30);

/// All callers (the relay and action/outcome reads) share a single retry
/// schedule. Permanent evidence waits for a deliberate user action.
pub(super) struct ReconnectGate {
    failure: Option<ConnectionFailure>,
    next_attempt: Option<Instant>,
    pause: Duration,
}

impl Default for ReconnectGate {
    fn default() -> Self {
        Self {
            failure: None,
            next_attempt: None,
            pause: MIN_PAUSE,
        }
    }
}

impl ReconnectGate {
    pub(super) fn denied(&self) -> Option<RuntimeError> {
        self.failure
            .as_ref()
            .filter(|_| self.next_attempt.is_none_or(|next| next > Instant::now()))
            .map(|failure| failure.error.clone())
    }

    pub(super) fn failed(&mut self, failure: ConnectionFailure) -> RuntimeError {
        self.next_attempt = failure
            .automatic_retry()
            .then(|| Instant::now() + self.pause);
        self.pause = (self.pause * 2).min(MAX_PAUSE);
        let error = failure.error.clone();
        self.failure = Some(failure);
        error
    }

    pub(super) fn failure(&self) -> Option<&ConnectionFailure> {
        self.failure.as_ref()
    }

    pub(super) fn next_attempt(&self) -> Option<Instant> {
        self.next_attempt
    }

    pub(super) fn retry_now(&mut self) {
        // A strict retry cannot turn a login/start requirement into an
        // interactive operation. The saved-dialog recovery owns that action.
        if self.failure.as_ref().is_some_and(|failure| {
            !matches!(
                failure.phase,
                ConnectionPhase::NeedsLogin
                    | ConnectionPhase::RuntimeStopped
                    | ConnectionPhase::ProjectUnavailable
            )
        }) {
            *self = Self::default();
        }
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ConnectionState {
    phase: ConnectionPhase,
    machine_name: Option<String>,
    diagnostic: Option<String>,
    pub(super) capabilities: Vec<svode_protocol::Capability>,
}

impl RemoteProject {
    pub(in crate::runtime) fn connection_status(&self, project_path: &str) -> Option<Value> {
        (self.uses_connection_recovery() && self.root_key() == project_path).then(|| {
            let mut value = json!(*self.connection_state.lock().unwrap());
            value["machineId"] = json!(self.address.machine_id);
            if let Some(phase) = *self.manually_paused.borrow() {
                value["phase"] = json!(phase);
                value["diagnostic"] = Value::Null;
            }
            value
        })
    }

    pub(in crate::runtime) async fn describe_action_error(
        &self,
        result: Result<Value, RuntimeError>,
        package: &tauri::PackageInfo,
    ) -> Result<Value, RuntimeError> {
        if !self.uses_connection_recovery() {
            return result;
        }
        match result {
            Err(RuntimeError::RuntimeUnavailable) => Err(RuntimeError::RemoteConnectionUnavailable),
            Err(RuntimeError::CapabilityUnavailable) => {
                let state = self.state.lock().await;
                let build = state
                    .client
                    .as_ref()
                    .map(|client| client.hello().build.as_str());
                let update_host = build
                    .and_then(|build| build.parse().ok())
                    .is_some_and(|build| std::cmp::Ord::cmp(&build, &package.version).is_lt());
                Err(RuntimeError::RemoteCapabilityUnavailable { update_host })
            }
            result => result,
        }
    }

    pub(super) fn publish_connection_state(
        &self,
        phase: ConnectionPhase,
        machine_name: Option<&str>,
        diagnostic: Option<&str>,
        deliver: &impl Fn(Value),
    ) {
        let mut state = self.connection_state.lock().unwrap();
        let rename = machine_name.is_some_and(|name| state.machine_name.as_deref() != Some(name));
        if state.phase == phase && !rename && state.diagnostic.as_deref() == diagnostic {
            return;
        }
        state.phase = phase;
        state.diagnostic = diagnostic.map(str::to_owned);
        if let Some(machine_name) = machine_name {
            state.machine_name = Some(machine_name.into());
        }
        if self.uses_connection_recovery() {
            let mut status = json!(*state);
            status["machineId"] = json!(self.address.machine_id);
            let payload = json!({ "projectPath": self.root_key(), "status": status });
            drop(state);
            deliver(json!({ "name": "runtime:connection", "payload": payload }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::remote::{channel_error, external_channel_open_error};
    use svode_protocol::{Generations, Rejection};
    use svode_runtime::channel::ChannelError;

    #[test]
    fn reconnect_pause_grows_and_an_authentication_failure_waits_for_explicit_login() {
        let mut gate = ReconnectGate::default();
        for delay in [250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000] {
            gate.failed(ConnectionFailure::ssh(
                ConnectionPhase::HostUnavailable,
                "network".into(),
            ));
            let pause = gate
                .next_attempt()
                .unwrap()
                .saturating_duration_since(Instant::now());
            assert!(pause <= Duration::from_millis(delay));
            assert!(pause > Duration::from_millis(delay - 100));
            assert!(gate.denied().is_some());
        }
        // A permanent service may restart itself. Probes stay join-only
        // while stopped; an explicit start belongs to the login dialog.
        gate.failed(ConnectionFailure::ssh(
            ConnectionPhase::RuntimeStopped,
            "stopped".into(),
        ));
        assert!(gate.next_attempt().is_some());
        gate.retry_now();
        assert!(gate.denied().is_some());
        gate.failed(ConnectionFailure::ssh(
            ConnectionPhase::NeedsLogin,
            "explicit login".into(),
        ));
        assert!(gate.next_attempt().is_none());
        assert!(gate.denied().is_some());
        gate.retry_now();
        assert!(gate.denied().is_some());
        gate.failed(ConnectionFailure::ssh(
            ConnectionPhase::Rejected,
            "key changed".into(),
        ));
        assert!(gate.next_attempt().is_none());
        gate.retry_now();
        assert!(gate.denied().is_none());
    }

    #[test]
    fn connection_failures_identify_which_side_must_update() {
        let range = |generation| Generations {
            min: generation,
            max: generation,
        };
        let rejection = |client, runtime| {
            ChannelError::Rejected(Rejection::IncompatibleGenerations {
                client: range(client),
                runtime: range(runtime),
            })
        };
        let phase = |client, runtime| {
            ConnectionPhase::from(external_channel_open_error(rejection(client, runtime)))
        };
        assert!(matches!(
            channel_error(rejection(2, 1)),
            RuntimeError::RuntimeUnavailable,
        ));
        assert!(phase(2, 1) == ConnectionPhase::UpdateHost);
        assert!(phase(1, 2) == ConnectionPhase::UpdateClient);
        assert!(ConnectionPhase::from(RuntimeError::AddressDenied) == ConnectionPhase::Rejected);
        assert!(
            ConnectionPhase::from(RuntimeError::CapabilityUnavailable)
                == ConnectionPhase::MissingCapability
        );
    }
}
