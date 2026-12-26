//! Host-bound project actions. The caller retains one admitted channel for
//! clone progress, credentials and outcome checks throughout the workflow.

use std::path::Path;

use serde_json::{Map, Value, json};
use svode_runtime::channel::{
    ChannelError, OperationKey, OperationOutcome, PositionedItem, RequestAddress,
};
use svode_runtime::identity::ProjectAddress;
use svode_runtime::project_open::{
    LOCAL_SELECT_OPERATION, LocalSelectionOutcome, OPEN_FOLDER_OPERATION, OPEN_OPERATION,
};
use svode_runtime::stream::Stream;
use svode_runtime::{Capability, RuntimeError};

use super::LocalHostRoute;
use crate::runtime::{
    copy_address,
    remote::{
        RemoteRoutes, channel_error,
        client::{OUTCOME_TIMEOUT, RECONNECT_INTERVAL},
        decode,
    },
};

#[allow(
    dead_code,
    reason = "prepared explicit local host workflows; window selection and recovery UI follow 7.3c"
)]
impl LocalHostRoute {
    fn require(&self, capability: Capability) -> Result<(), RuntimeError> {
        if self.channel.hello().capabilities.contains(&capability) {
            Ok(())
        } else {
            Err(RuntimeError::CapabilityUnavailable)
        }
    }

    async fn local_open_call<T: serde::de::DeserializeOwned>(
        &self,
        operation: &str,
        params: Map<String, Value>,
    ) -> Result<T, RuntimeError> {
        self.require(Capability::LocalProjectOpen)?;
        let key = self.channel.operation_key();
        let reply = self
            .channel
            .call_keyed(RequestAddress::Host, operation, params, key)
            .await
            .map_err(|error| match error {
                ChannelError::Closed | ChannelError::UnexpectedReply => {
                    RuntimeError::CreationOutcomeUnknown { key }
                }
                error => channel_error(error),
            })?;
        decode(reply)
    }

    pub(super) async fn open_project_path(
        &self,
        path: &Path,
    ) -> Result<ProjectAddress, RuntimeError> {
        self.local_open_call(
            OPEN_OPERATION,
            Map::from_iter([("path".into(), json!(path))]),
        )
        .await
    }

    pub(super) async fn select_registered(
        &self,
        address: &ProjectAddress,
        expected_path: &Path,
        record_open: bool,
    ) -> Result<LocalSelectionOutcome, RuntimeError> {
        if address.machine_id != self.channel.hello().machine.id {
            return Err(RuntimeError::AddressDenied);
        }
        self.local_open_call(
            LOCAL_SELECT_OPERATION,
            Map::from_iter([
                ("address".into(), json!(address)),
                ("expectedPath".into(), json!(expected_path)),
                ("recordOpen".into(), json!(record_open)),
            ]),
        )
        .await
    }

    /// Explicit readback never replays a mutation, including selection or
    /// clone. A different instance cannot confirm an old operation key.
    pub(crate) async fn check_local_provisioning(
        &self,
        operation: &str,
        key: OperationKey,
    ) -> Result<OperationOutcome, RuntimeError> {
        if !matches!(
            operation,
            OPEN_OPERATION
                | OPEN_FOLDER_OPERATION
                | LOCAL_SELECT_OPERATION
                | "create_project"
                | "project_clone"
        ) {
            return Err(RuntimeError::AddressDenied);
        }
        if key.instance_id != self.channel.hello().instance_id {
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        self.channel
            .operation_outcome(RequestAddress::Host, operation, key)
            .await
            .map_err(channel_error)
    }

    /// Confirm registry absence, and for an explicit delete-files request
    /// also absence of the exact previously selected host path. Registry
    /// absence alone cannot confirm filesystem deletion.
    pub(crate) async fn check_local_removal(
        &self,
        address: &ProjectAddress,
        deleted_path: Option<&Path>,
    ) -> Result<(), RuntimeError> {
        if address.machine_id != self.channel.hello().machine.id {
            return Err(RuntimeError::AddressDenied);
        }
        if self
            .registered_projects()
            .await?
            .iter()
            .any(|record| &record.address == address)
        {
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        if let Some(path) = deleted_path {
            let exists = self
                .call("project_target_exists", json!({"path":path}))
                .await?;
            if exists != Value::Bool(false) {
                return Err(RuntimeError::OperationOutcomeUnknown);
            }
        }
        Ok(())
    }

    /// Prepared native picker / provisioning adapter. No ordinary operation
    /// may infer its owner from the selected project window.
    pub(crate) async fn provisioning_call(
        &self,
        operation: &str,
        mut params: Value,
        progress: Option<&Stream>,
    ) -> Result<Value, RuntimeError> {
        match operation {
            OPEN_FOLDER_OPERATION => {
                let Value::Object(params) = params else {
                    return Err(RuntimeError::AddressDenied);
                };
                self.local_open_call(operation, params).await
            }
            "create_project"
            | "project_target_exists"
            | "git_credential_plan_clone"
            | "git_credential_save_clone"
            | "git_credential_check_clone" => self.call(operation, params).await,
            "delete_project" => {
                let id = params
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or(RuntimeError::AddressDenied)?;
                let address = ProjectAddress {
                    machine_id: self.channel.hello().machine.id,
                    project_id: id.into(),
                };
                if params
                    .get("hostAddress")
                    .is_some_and(|value| !value.is_null() && value != &json!(address))
                {
                    return Err(RuntimeError::AddressDenied);
                }
                params["hostAddress"] = json!(address);
                self.call(operation, params).await
            }
            "project_clone" => {
                self.require(Capability::ProjectProvisioning)?;
                // The progress ID belongs to this exact connection and
                // accepted clone, not to the renderer or to another project.
                let Some(progress) = progress else {
                    params["progressId"] = Value::Null;
                    return self.call(operation, params).await;
                };
                let id = uuid::Uuid::new_v4().to_string();
                let mut follower = self
                    .channel
                    .follow(
                        RequestAddress::Host,
                        Capability::ProjectProvisioning,
                        id.clone(),
                        None,
                    )
                    .await
                    .map_err(channel_error)?;
                params["progressId"] = json!(id);
                let call = self.call(operation, params);
                tokio::pin!(call);
                loop {
                    tokio::select! {
                        result = &mut call => return result,
                        item = follower.next() => match item {
                            Ok(Some(PositionedItem::Snapshot { value, .. } | PositionedItem::Delta { value, .. })) if !value.is_null() => {
                                if !progress.send(value) {
                                    // Losing the presentation stream is not
                                    // a second clone nor a cancel of accepted host work.
                                    drop(follower);
                                    return call.await;
                                }
                            }
                            Ok(Some(_)) => {},
                            Ok(None) | Err(_) => return call.await,
                        }
                    }
                }
            }
            _ => Err(RuntimeError::AddressDenied),
        }
    }
}

impl RemoteRoutes {
    /// Wait for the existing Home relay's join-only recovery. Do not select
    /// a project, start the server or reuse a credential workflow.
    pub(in crate::runtime) async fn check_home_creation(
        &self,
        operation: &str,
        key: Option<OperationKey>,
    ) -> Result<Value, RuntimeError> {
        if !matches!(operation, "create_project" | "project_clone") {
            return Err(RuntimeError::AddressDenied);
        }
        let outcome = tokio::time::timeout(OUTCOME_TIMEOUT, async {
            let host = loop {
                if let Some(host) = self.retained_local_home().await {
                    break host;
                }
                tokio::time::sleep(RECONNECT_INTERVAL).await;
            };
            host.require(Capability::ProjectProvisioning)?;
            let Some(key) = key.filter(|key| key.instance_id == host.native_instance()) else {
                // A registration has no durable attempt ID. Even a matching
                // path in the current catalogue cannot prove this attempt.
                host.registered_projects().await?;
                return Ok(OperationOutcome::Unknown);
            };
            host.check_local_provisioning(operation, key).await
        })
        .await
        .map_err(|_| RuntimeError::OperationOutcomeUnknown)??;
        // A refused read is not a recorded failure of the original write.
        Ok(json!(outcome))
    }

    /// The renderer's own-installation provisioning workflow uses the Home
    /// connection for clone, refusal receipt, credentials and progress. A
    /// missing or detached Home cannot be replaced by a fresh short join or
    /// the selected project window, even while another host client is alive.
    pub(crate) async fn try_local_home_provisioning(
        &self,
        operation: &str,
        params: &Value,
        progress: Option<&Stream>,
        copy_session: Option<u64>,
    ) -> Result<Option<Value>, RuntimeError> {
        if !matches!(
            operation,
            OPEN_FOLDER_OPERATION
                | "create_project"
                | "project_clone"
                | "project_target_exists"
                | "delete_project"
                | "git_credential_plan_clone"
                | "git_credential_save_clone"
                | "git_credential_check_clone"
        ) {
            return Ok(None);
        }
        if copy_session.is_some() || copy_address::has_remote_path_argument(params) {
            return Err(RuntimeError::AddressDenied);
        }
        let host = self
            .retained_local_home()
            .await
            .ok_or(RuntimeError::RuntimeUnavailable)?;
        host.provisioning_call(operation, params.clone(), progress)
            .await
            .map(Some)
    }
}
