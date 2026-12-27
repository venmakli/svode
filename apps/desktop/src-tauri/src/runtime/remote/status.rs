use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use svode_protocol::{Rejection, RuntimeError};
use svode_runtime::channel::ChannelError;
use tokio::time::Instant;

use super::RemoteProject;

pub(crate) use svode_client::recovery::{ConnectionFailure, ConnectionPhase};

/// Native monotonic time only. The session owns all retry deadlines.
pub(super) fn elapsed() -> Duration {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

pub(crate) fn channel_failure(error: ChannelError) -> ConnectionFailure {
    if matches!(
        error,
        ChannelError::Rejected(Rejection::MachineChanged { .. })
    ) {
        return ConnectionFailure::machine_changed();
    }
    super::external_channel_open_error(error).into()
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
            if let Some(phase) = self.access.borrow().phase() {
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
