//! Registered catalogue reads on the verified host channel. They never
//! assign the selected copy to a window or discover a new project.

use serde_json::{Map, Value, json};
use svode_runtime::channel::{ChannelClient, RequestAddress, SignalNotification};
use svode_runtime::identity::ProjectAddress;
use svode_runtime::project_open::{
    KnownProject, LIST_LOCAL_PROJECTS_OPERATION, LIST_OPERATION, SNAPSHOT_OPERATION,
};
use svode_runtime::projects::SpaceInfo;
use svode_runtime::{Capability, RuntimeError};

use super::{LocalHostIntent, LocalHostRoute};
use crate::runtime::remote::{RemoteRoutes, channel_error, decode};

#[allow(
    dead_code,
    reason = "prepared target, host hold delivery completed in 7.3b.3"
)]
impl LocalHostRoute {
    fn catalogue_client(&self) -> Result<&ChannelClient, RuntimeError> {
        if !self
            .channel
            .hello()
            .capabilities
            .contains(&Capability::ProjectCatalogue)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        Ok(&self.channel)
    }

    async fn catalogue_read<T: serde::de::DeserializeOwned>(
        &self,
        operation: &str,
        params: Map<String, Value>,
    ) -> Result<T, RuntimeError> {
        let value = self
            .catalogue_client()?
            .call(RequestAddress::Host, operation, params)
            .await
            .map_err(channel_error)?;
        decode(value)
    }

    pub(crate) async fn list_registered_projects(&self) -> Result<Vec<SpaceInfo>, RuntimeError> {
        self.catalogue_read(LIST_LOCAL_PROJECTS_OPERATION, Map::new())
            .await
    }

    pub(crate) async fn registered_projects(&self) -> Result<Vec<KnownProject>, RuntimeError> {
        let records: Vec<KnownProject> = self.catalogue_read(LIST_OPERATION, Map::new()).await?;
        if records
            .iter()
            .any(|record| record.address.machine_id != self.channel.hello().machine.id)
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(records)
    }

    pub(crate) async fn registered_snapshot(
        &self,
        address: &ProjectAddress,
    ) -> Result<SpaceInfo, RuntimeError> {
        if address.machine_id != self.channel.hello().machine.id {
            return Err(RuntimeError::AddressDenied);
        }
        let snapshot: SpaceInfo = self
            .catalogue_read(
                SNAPSHOT_OPERATION,
                Map::from_iter([("address".into(), json!(address))]),
            )
            .await?;
        if snapshot.id != address.project_id {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(snapshot)
    }

    pub(crate) async fn set_catalogue_interest(&self, enabled: bool) -> Result<(), RuntimeError> {
        self.catalogue_client()?
            .set_signal_interest(RequestAddress::Host, Capability::ProjectCatalogue, enabled)
            .await
            .map_err(channel_error)
    }

    // The host connection consumer owns the reader, not each snapshot.
    pub(crate) async fn next_host_signal(&self) -> Result<SignalNotification, RuntimeError> {
        self.channel.next_signal().await.map_err(channel_error)
    }
}

impl RemoteRoutes {
    /// Home refresh is a read of the admitted local host, not a new startup
    /// intent. An unavailable host cannot substitute client-local files.
    pub(crate) async fn refresh_local_catalogue(&self) -> Result<Vec<SpaceInfo>, RuntimeError> {
        if let Some(host) = self.retained_local_home().await {
            return host.list_registered_projects().await;
        }
        self.local_host(LocalHostIntent::JoinOnly)
            .await?
            .list_registered_projects()
            .await
    }
}
