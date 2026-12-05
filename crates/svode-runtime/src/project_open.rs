//! Host-scoped selection and opening of existing projects by the installation owner.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::channel::ResolvedAddress;
use crate::error::AppError;
use crate::identity::{ProjectAddress, RuntimeHost};
use crate::registry::{ChannelReply, Invocation, decode_parameters, encode_result};
use crate::{Capability, ChannelCapability, ChannelRegistry, Kind, RuntimeError, Scope};

pub const OPEN_OPERATION: &str = "local_project_open";
pub const LIST_OPERATION: &str = "list_host_projects";
/// Full Home projection from one registry snapshot.
pub const LIST_LOCAL_PROJECTS_OPERATION: &str = "list_projects";
/// Passive metadata for one registered copy. Unlike selection this never opens or repairs it.
pub const SNAPSHOT_OPERATION: &str = "read_host_project_snapshot";
pub const SELECT_OPERATION: &str = "select_host_project";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenParameters {
    path: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListParameters {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotParameters {
    address: ProjectAddress,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProjectSelection {
    Registered { address: ProjectAddress },
    Path { path: PathBuf },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KnownProject {
    pub address: ProjectAddress,
    pub path: String,
}

/// Only the standalone local placement binds this operation. Its socket
/// authenticates the operating-system account before requesting a registry.
pub fn bind<F, T>(owner: F) -> ChannelCapability
where
    F: Fn(PathBuf) -> T + Send + Sync + 'static,
    T: Future<Output = Result<ProjectAddress, RuntimeError>> + Send + 'static,
{
    let owner = Arc::new(owner);
    ChannelCapability {
        capability: Capability::LocalProjectOpen,
        select: |name| (name == OPEN_OPERATION).then_some((Scope::Host, Kind::Create)),
        dispatch: Box::new(move |_, invocation| {
            let owner = owner.clone();
            Box::pin(async move {
                let params: OpenParameters = decode_parameters(host_parameters(invocation)?)?;
                if !params.path.is_absolute() {
                    return Err(RuntimeError::AddressDenied);
                }
                project_reply(owner(params.path).await?).await
            })
        }),
        authorize_outcome: Box::new(|address| Box::pin(std::future::ready(admit_host(&address)))),
    }
}

/// The read-only local Interface intentionally has no ProjectSelection
/// authority. Existing owner-device channels keep their original capability.
impl ChannelRegistry {
    pub fn with_project_catalogue(mut self, runtime: Arc<RuntimeHost>) -> Self {
        self.push(ChannelCapability {
            capability: Capability::ProjectCatalogue,
            select: |name| match name {
                LIST_LOCAL_PROJECTS_OPERATION | LIST_OPERATION | SNAPSHOT_OPERATION => {
                    Some((Scope::Host, Kind::Read))
                }
                _ => None,
            },
            dispatch: Box::new(move |name, invocation| {
                let runtime = runtime.clone();
                let operation =
                    CatalogueOperation::lookup(name).expect("selected catalogue operation");
                Box::pin(async move {
                    catalogue_reply(runtime, operation, host_parameters(invocation)?).await
                })
            }),
            authorize_outcome: Box::new(|address| {
                Box::pin(std::future::ready(admit_host(&address)))
            }),
        });
        self
    }
    /// Bind only after the channel has authenticated and registered the owner device.
    pub fn with_project_selection<F, T>(mut self, runtime: Arc<RuntimeHost>, open: F) -> Self
    where
        F: Fn(ProjectSelection) -> T + Send + Sync + 'static,
        T: Future<Output = Result<ProjectAddress, RuntimeError>> + Send + 'static,
    {
        let open = Arc::new(open);
        self.push(ChannelCapability {
            capability: Capability::ProjectSelection,
            select: |name| match name {
                LIST_OPERATION | SNAPSHOT_OPERATION => Some((Scope::Host, Kind::Read)),
                SELECT_OPERATION => Some((Scope::Host, Kind::Create)),
                _ => None,
            },
            dispatch: Box::new(move |name, invocation| {
                let catalogue = CatalogueOperation::lookup(name);
                let runtime = runtime.clone();
                let open = open.clone();
                Box::pin(async move {
                    let params = host_parameters(invocation)?;
                    if let Some(operation) = catalogue {
                        return catalogue_reply(runtime, operation, params).await;
                    }
                    let selection: ProjectSelection = decode_parameters(params)?;
                    if matches!(&selection, ProjectSelection::Path { path } if !path.is_absolute())
                    {
                        return Err(RuntimeError::AddressDenied);
                    }
                    project_reply(open(selection).await?).await
                })
            }),
            authorize_outcome: Box::new(|address| {
                Box::pin(std::future::ready(admit_host(&address)))
            }),
        });
        self
    }
}

#[derive(Clone, Copy)]
enum CatalogueOperation {
    LocalList,
    Addresses,
    Snapshot,
}

impl CatalogueOperation {
    fn lookup(name: &str) -> Option<Self> {
        match name {
            LIST_LOCAL_PROJECTS_OPERATION => Some(Self::LocalList),
            LIST_OPERATION => Some(Self::Addresses),
            SNAPSHOT_OPERATION => Some(Self::Snapshot),
            _ => None,
        }
    }
}

async fn catalogue_reply(
    runtime: Arc<RuntimeHost>,
    operation: CatalogueOperation,
    params: Value,
) -> Result<ChannelReply, RuntimeError> {
    match operation {
        CatalogueOperation::LocalList => {
            let _: ListParameters = decode_parameters(params)?;
            let list =
                tokio::task::spawn_blocking(move || crate::project_catalogue::list(&runtime))
                    .await
                    .map_err(|_| RuntimeError::RuntimeUnavailable)??;
            project_reply(list).await
        }
        CatalogueOperation::Addresses => {
            let _: ListParameters = decode_parameters(params)?;
            let records = tokio::task::spawn_blocking(move || {
                Ok::<_, AppError>(
                    runtime
                        .projects()?
                        .spaces
                        .into_iter()
                        .map(|record| KnownProject {
                            address: runtime.local_project_address(record.id),
                            path: record.path,
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)??;
            project_reply(records).await
        }
        CatalogueOperation::Snapshot => {
            let SnapshotParameters { address } = decode_parameters(params)?;
            let info = tokio::task::spawn_blocking(move || {
                let entry = runtime
                    .resolve_project(&address)
                    .map_err(|_| RuntimeError::AddressDenied)?;
                Ok::<_, RuntimeError>(crate::project_provisioning::listed_project_info(&entry))
            })
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)??;
            project_reply(info).await
        }
    }
}

fn host_parameters(invocation: Invocation) -> Result<Value, RuntimeError> {
    match invocation {
        Invocation::Channel { params, address } => {
            admit_host(&address)?;
            Ok(Value::Object(params))
        }
        _ => Err(RuntimeError::AddressDenied),
    }
}

fn admit_host(address: &ResolvedAddress) -> Result<(), RuntimeError> {
    if matches!(address, ResolvedAddress::Host) {
        Ok(())
    } else {
        Err(RuntimeError::AddressDenied)
    }
}

async fn project_reply(
    result: impl Serialize + Send + 'static,
) -> Result<ChannelReply, RuntimeError> {
    Ok(ChannelReply {
        encoded: encode_result(result, true).await?,
        stop: None,
    })
}
