//! Passive import recovery on the original installation's existing owner.
//! The renderer's native path names a registered copy, never a new opening.

use std::path::Path;

use serde_json::Value;
use svode_runtime::channel::{OperationKey, OperationOutcome, RequestAddress};
use svode_runtime::{Capability, RuntimeError};

use super::LocalHostIntent;
use crate::runtime::remote::{
    RemoteRoutes,
    client::{OUTCOME_TIMEOUT, RECONNECT_INTERVAL},
};

impl RemoteRoutes {
    /// An import outcome is a read of a previously admitted key. A detached
    /// renderer may join the current installation, but cannot start it,
    /// register a project, or reissue the publication.
    pub(in crate::runtime::remote) async fn check_detached_local_import(
        &self,
        project_path: &str,
        key: Option<OperationKey>,
        operation_id: Option<uuid::Uuid>,
    ) -> Result<Value, RuntimeError> {
        let unknown = || RuntimeError::OperationOutcomeUnknown;
        let path = Path::new(project_path);
        if !path.is_absolute() || svode_core::system_path::is_network_path(project_path) {
            return Err(RuntimeError::AddressDenied);
        }
        let host = self
            .local_host(LocalHostIntent::JoinOnly)
            .await
            .map_err(|_| unknown())?;
        let channel = &host.channel;
        let key = match (key, operation_id) {
            (Some(key), None) if key.instance_id == channel.hello().instance_id => key,
            (Some(_), None) => return Err(unknown()),
            (None, Some(key)) => OperationKey {
                instance_id: channel.hello().instance_id,
                key,
            },
            _ => return Err(RuntimeError::AddressDenied),
        };
        if !channel
            .hello()
            .capabilities
            .contains(&Capability::AttachmentImport)
        {
            return Err(unknown());
        }
        tokio::time::timeout(OUTCOME_TIMEOUT, async {
            let records = host.registered_projects().await.map_err(|_| unknown())?;
            // A native folder may have been selected through a symlink alias.
            // Resolve only folder identity (not any project contents) and refuse
            // ambiguous registrations. The runtime independently checks the
            // issued address and binds the outcome key to that exact source.
            let path = path.to_owned();
            let address = tokio::task::spawn_blocking(move || {
                let canonical = path.canonicalize().ok();
                let mut matching = records.into_iter().filter(|record| {
                    Path::new(&record.path) == path
                        || canonical.as_ref().is_some_and(|canonical| {
                            Path::new(&record.path)
                                .canonicalize()
                                .is_ok_and(|registered| &registered == canonical)
                        })
                });
                let record = matching.next()?;
                matching.next().is_none().then_some(record.address)
            })
            .await
            .map_err(|_| unknown())?
            .ok_or_else(unknown)?;
            loop {
                match channel
                    .operation_outcome(
                        RequestAddress::Project {
                            project: address.clone(),
                        },
                        "attachments_import_file",
                        key,
                    )
                    .await
                    .map_err(|_| unknown())?
                {
                    OperationOutcome::Completed { value } => return Ok(value),
                    OperationOutcome::Failed { error } => return Err(error),
                    OperationOutcome::Unknown => return Err(unknown()),
                    OperationOutcome::Running => tokio::time::sleep(RECONNECT_INTERVAL).await,
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err(unknown()))
    }
}
