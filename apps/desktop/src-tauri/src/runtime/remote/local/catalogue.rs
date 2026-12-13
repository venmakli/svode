//! Registered catalogue reads on the verified host channel. They never
//! assign the selected copy to a window or discover a new project.

use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use svode_runtime::channel::{ChannelClient, RequestAddress, SignalNotification};
use svode_runtime::identity::ProjectAddress;
use svode_runtime::project_open::{
    KnownProject, LIST_LOCAL_PROJECTS_OPERATION, LIST_OPERATION, SNAPSHOT_OPERATION,
};
use svode_runtime::projects::SpaceInfo;
use svode_runtime::{Capability, RuntimeError};

use super::{LocalHostIntent, LocalHostRoute};
use crate::runtime::remote::{RemoteProject, RemoteRoutes, channel_error, decode};
use crate::ssh::catalog::copies::CopyContext;

#[allow(
    dead_code,
    reason = "prepared target, host hold delivery completed in 7.3b.3"
)]
impl LocalHostRoute {
    /// Only explicit Retry invokes the owner scan. Catalogue calls, signal
    /// reads and reconnections stay join-only, even for a missing folder.
    pub(crate) async fn recheck_projects(&self) -> Result<(), RuntimeError> {
        let channel = self.catalogue_client()?;
        if !channel
            .hello()
            .capabilities
            .contains(&Capability::LocalProjectOpen)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        decode(
            channel
                .call(
                    RequestAddress::Host,
                    svode_runtime::project_open::LOCAL_RECHECK_OPERATION,
                    Map::new(),
                )
                .await
                .map_err(channel_error)?,
        )
    }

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

    async fn validated_registered_projects(&self) -> Result<Vec<KnownProject>, RuntimeError> {
        let records = self.registered_projects().await?;
        let mut seen = std::collections::HashSet::new();
        if records.iter().any(|record| {
            record.address.project_id.is_empty()
                || !Path::new(&record.path).is_absolute()
                || !seen.insert(&record.address)
        }) {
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

impl RemoteRoutes {
    pub(crate) async fn registered_copy_records(
        &self,
        machine: uuid::Uuid,
        caller: svode_core::runtime::identity::CallerIdentity,
    ) -> Result<Vec<KnownProject>, RuntimeError> {
        let host = match self.retained_local_home().await {
            Some(host) => host,
            None => Arc::new(self.local_host(LocalHostIntent::JoinOnly).await?),
        };
        if host.channel.hello().machine.id != machine || host.channel.hello().caller != caller {
            return Err(RuntimeError::AddressDenied);
        }
        host.validated_registered_projects().await
    }

    /// Search is an exact registered local read, not a reconciliation of the
    /// device's linked-copy catalogue. Join only and reuse the same saved
    /// path proof and metadata route without touching any association.
    pub(in crate::runtime) async fn saved_local_search_route(
        &self,
        path: &str,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        let host = self.local_host(LocalHostIntent::JoinOnly).await?;
        let context = CopyContext::Client {
            machine: host.channel.hello().machine.clone(),
            caller: host.channel.hello().caller,
            registered: Some(host.validated_registered_projects().await?),
        };
        let record = context.local_path(path)?;
        drop(host);
        self.linked_local_route(&record, true, false).await
    }

    /// Linked metadata uses a detached exact registered address and an
    /// already-serving installation. Only a session source action admits
    /// the operational stores, never a passive catalogue/peek.
    pub(in crate::runtime::remote) async fn linked_local_route(
        &self,
        record: &KnownProject,
        passive: bool,
        activate: bool,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        let host = self.local_host(LocalHostIntent::JoinOnly).await?;
        let path = PathBuf::from(&record.path);
        if host.channel.hello().machine.id != record.address.machine_id || !path.is_absolute() {
            return Err(RuntimeError::AddressDenied);
        }
        let snapshot = host.registered_snapshot(&record.address).await?;
        if snapshot.status != svode_core::index::resolver::SpaceStatus::Ready
            || Path::new(&snapshot.path) != path
        {
            return Err(RuntimeError::AddressDenied);
        }
        let canonical = tokio::task::spawn_blocking({
            let path = path.clone();
            move || path.canonicalize()
        })
        .await
        .map_err(|_| RuntimeError::RuntimeUnavailable)?
        .map_err(|_| RuntimeError::RemoteConnectionUnavailable)?;
        if !passive && activate {
            match host
                .select_registered(&record.address, &path, false)
                .await?
            {
                svode_runtime::project_open::LocalSelectionOutcome::Opened { address }
                    if address == record.address => {}
                _ => return Err(RuntimeError::AddressDenied),
            }
        }
        let route = Arc::new(RemoteProject::local(
            path,
            canonical,
            record.address.clone(),
            host.control,
            None,
        ));
        if passive {
            route.install_metadata_channel(host.channel).await?;
        } else {
            let mut state = route.state.lock().await;
            if let Err(error) = route.install_channel(&mut state, host.channel, None).await {
                // A registered but unserved source remains a read-only
                // snapshot until the user asks to activate it.
                return Err(
                    if !activate && matches!(error, RuntimeError::AddressDenied) {
                        RuntimeError::RemoteConnectionUnavailable
                    } else {
                        error
                    },
                );
            }
        }
        Ok(route)
    }
}
