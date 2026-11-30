use serde::Serialize;
use serde_json::{Value, json};
use svode_runtime::RuntimeError;

use super::RemoteProject;

#[derive(Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum ConnectionPhase {
    #[default]
    Connecting,
    Connected,
    Reconnecting,
    Restarted,
    Rejected,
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

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ConnectionState {
    phase: ConnectionPhase,
    machine_name: Option<String>,
}

impl RemoteProject {
    pub(in crate::runtime) fn connection_status(&self, project_path: &str) -> Option<Value> {
        (self.is_external() && self.root_key() == project_path)
            .then(|| json!(*self.connection_state.lock().unwrap()))
    }

    pub(in crate::runtime) async fn describe_action_error(
        &self,
        result: Result<Value, RuntimeError>,
        package: &tauri::PackageInfo,
    ) -> Result<Value, RuntimeError> {
        if !self.is_external() {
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
        deliver: &impl Fn(Value),
    ) {
        let mut state = self.connection_state.lock().unwrap();
        let rename = machine_name.is_some_and(|name| state.machine_name.as_deref() != Some(name));
        if state.phase == phase && !rename {
            return;
        }
        state.phase = phase;
        if let Some(machine_name) = machine_name {
            state.machine_name = Some(machine_name.into());
        }
        if self.is_external() {
            let payload = json!({ "projectPath": self.root_key(), "status": *state });
            drop(state);
            deliver(json!({ "name": "runtime:connection", "payload": payload }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::remote::{channel_error, external_channel_open_error};
    use svode_runtime::channel::{ChannelError, Generations, Rejection};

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
