//! Host-scoped selection and opening of existing projects by the installation owner.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::channel::ResolvedAddress;
use crate::error::AppError;
use crate::identity::{ProjectAddress, RuntimeHost};
use crate::lifecycle::Lifecycle;
use crate::registry::{ChannelReply, Invocation, decode_parameters, encode_result};
use crate::{Capability, ChannelCapability, ChannelRegistry, Kind, RuntimeError, Scope};
use svode_core::project::registry::{ProjectRegistry, RegistryEntry};

pub const OPEN_OPERATION: &str = "local_project_open";
pub const OPEN_FOLDER_OPERATION: &str = "open_project_folder";
pub const LOCAL_LAST_VIEW_OPERATION: &str = "local_last_view";
pub const LOCAL_SET_LAST_VIEW_OPERATION: &str = "local_set_last_view";
pub const LOCAL_SELECT_OPERATION: &str = "local_project_select";
pub const LOCAL_RECHECK_OPERATION: &str = "local_recheck_projects";
pub const LOCAL_CONFIG_REPAIR_READ: &str = "local_config_repair_read";
pub const LOCAL_CONFIG_REPAIR_RESOLVE: &str = "local_config_repair_resolve";
pub const LOCAL_NATIVE_PROJECT_PATH: &str = "local_native_project_path";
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
struct LocalSelectParameters {
    address: ProjectAddress,
    #[serde(rename = "expectedPath")]
    expected_path: PathBuf,
    #[serde(rename = "recordOpen")]
    record_open: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListParameters {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotParameters {
    address: ProjectAddress,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeProjectParameters {
    address: ProjectAddress,
    expected_path: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigRepairParameters {
    address: ProjectAddress,
    expected_path: PathBuf,
    expected_canonical: PathBuf,
    action: crate::git::config_repair::ConfigRepairAction,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProjectSelection {
    Registered { address: ProjectAddress },
    Path { path: PathBuf },
}

/// Local explicit selection can preserve the historical unreadable-config
/// window without falsely admitting normal project operations or stores.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocalSelectionOutcome {
    Opened {
        address: ProjectAddress,
    },
    ConfigUnreadable {
        address: ProjectAddress,
        project: Box<crate::projects::SpaceInfo>,
        canonical_path: PathBuf,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KnownProject {
    pub address: ProjectAddress,
    pub path: String,
}

/// Only the standalone local placement binds this operation. Its socket
/// authenticates the operating-system account before requesting a registry.
pub fn bind<F, T, G, U, H, V, R, W, C, X>(
    runtime: Arc<RuntimeHost>,
    lifecycle: Lifecycle,
    owner: F,
    folder: G,
    registered: H,
    repair: R,
    recheck: C,
) -> ChannelCapability
where
    F: Fn(PathBuf) -> T + Send + Sync + 'static,
    T: Future<Output = Result<ProjectAddress, RuntimeError>> + Send + 'static,
    G: Fn(PathBuf) -> U + Send + Sync + 'static,
    U: Future<Output = Result<crate::projects::SpaceInfo, RuntimeError>> + Send + 'static,
    H: Fn(ProjectAddress, PathBuf, bool) -> V + Send + Sync + 'static,
    V: Future<Output = Result<LocalSelectionOutcome, RuntimeError>> + Send + 'static,
    R: Fn(ProjectAddress, PathBuf, PathBuf, crate::git::config_repair::ConfigRepairAction) -> W
        + Send
        + Sync
        + 'static,
    W: Future<Output = Result<Value, RuntimeError>> + Send + 'static,
    C: Fn() -> X + Send + Sync + 'static,
    X: Future<Output = Result<(), RuntimeError>> + Send + 'static,
{
    let owner = Arc::new(owner);
    let folder = Arc::new(folder);
    let registered = Arc::new(registered);
    let repair = Arc::new(repair);
    let recheck = Arc::new(recheck);
    ChannelCapability {
        capability: Capability::LocalProjectOpen,
        select: crate::registry::OperationMembership::Interface(|name| match name {
            LOCAL_LAST_VIEW_OPERATION | LOCAL_NATIVE_PROJECT_PATH | LOCAL_CONFIG_REPAIR_READ => {
                Some((Scope::Host, Kind::Read))
            }
            LOCAL_SET_LAST_VIEW_OPERATION
            | LOCAL_CONFIG_REPAIR_RESOLVE
            | LOCAL_RECHECK_OPERATION => Some((Scope::Host, Kind::Change)),
            OPEN_OPERATION | OPEN_FOLDER_OPERATION | LOCAL_SELECT_OPERATION => {
                Some((Scope::Host, Kind::Create))
            }
            _ => None,
        }),
        dispatch: Box::new(move |name, invocation| {
            let runtime = runtime.clone();
            let lifecycle = lifecycle.clone();
            let retry = (name == LOCAL_RECHECK_OPERATION).then(|| recheck.clone());
            let view_operation = matches!(
                name,
                LOCAL_LAST_VIEW_OPERATION | LOCAL_SET_LAST_VIEW_OPERATION
            )
            .then(|| name == LOCAL_SET_LAST_VIEW_OPERATION);
            let owner = owner.clone();
            let folder = folder.clone();
            let registered = registered.clone();
            let native_path = name == LOCAL_NATIVE_PROJECT_PATH;
            let repair_write = match name {
                LOCAL_CONFIG_REPAIR_READ => Some(false),
                LOCAL_CONFIG_REPAIR_RESOLVE => Some(true),
                _ => None,
            };
            let repair = repair.clone();
            let is_folder = name == OPEN_FOLDER_OPERATION;
            let is_registered = name == LOCAL_SELECT_OPERATION;
            Box::pin(async move {
                let params = host_parameters(invocation)?;
                if let Some(recheck) = retry {
                    let _: ListParameters = decode_parameters(params)?;
                    recheck().await?;
                    return project_reply(()).await;
                }
                if let Some(write) = view_operation {
                    return local_view_reply(runtime, lifecycle, write, params).await;
                }
                if let Some(write) = repair_write {
                    let params: ConfigRepairParameters = decode_parameters(params)?;
                    if params.action.writes() != write {
                        return Err(RuntimeError::AddressDenied);
                    }
                    return project_reply(
                        repair(
                            params.address,
                            params.expected_path,
                            params.expected_canonical,
                            params.action,
                        )
                        .await?,
                    )
                    .await;
                }
                if native_path {
                    let params: NativeProjectParameters = decode_parameters(params)?;
                    let proof = tokio::task::spawn_blocking(move || {
                        let entry = runtime
                            .resolve_project(&params.address)
                            .map_err(|_| RuntimeError::AddressDenied)?;
                        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                        if let Some(gate) = lifecycle.startup_gate() {
                            let registry = catalogue_registry(&runtime, Some(&lifecycle))?;
                            if !registry.spaces.contains(&entry)
                                || !gate
                                    .catalogue_rows(&registry, std::slice::from_ref(&entry))?
                                    .first()
                                    .is_some_and(|info| {
                                        info.status
                                            == svode_core::index::resolver::SpaceStatus::Ready
                                    })
                            {
                                return Err(RuntimeError::AddressDenied);
                            }
                        }
                        if Path::new(&entry.path) != params.expected_path
                            || !svode_core::project::registry::find_by_path(
                                runtime.config_dir(),
                                &params.expected_path,
                            )
                            .is_ok_and(|entry| entry.id == params.address.project_id)
                        {
                            return Err(RuntimeError::AddressDenied);
                        }
                        crate::content_source::native::NativePathProof::inspect(
                            &params.expected_path,
                            true,
                        )
                    })
                    .await
                    .map_err(|_| RuntimeError::RuntimeUnavailable)??;
                    return project_reply(proof).await;
                }
                if is_registered {
                    let LocalSelectParameters {
                        address,
                        expected_path,
                        record_open,
                    } = decode_parameters(params)?;
                    if !expected_path.is_absolute() {
                        return Err(RuntimeError::AddressDenied);
                    }
                    return project_reply(registered(address, expected_path, record_open).await?)
                        .await;
                }
                let params: OpenParameters = decode_parameters(params)?;
                if !params.path.is_absolute() {
                    return Err(RuntimeError::AddressDenied);
                }
                if is_folder {
                    return project_reply(folder(params.path).await?).await;
                }
                project_reply(owner(params.path).await?).await
            })
        }),
        routine_outcome: None,
        authorize_outcome: Box::new(|address| Box::pin(std::future::ready(admit_host(&address)))),
    }
}

/// Device window intent is stored in the existing server-owned registry, not
/// a second local-client store. Only the authenticated local Interface binds it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalLastView {
    pub last_view: Option<svode_core::project::registry::LastView>,
    pub last_active: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetLocalLastView {
    view: svode_core::project::registry::LastView,
}

async fn local_view_reply(
    runtime: Arc<RuntimeHost>,
    lifecycle: Lifecycle,
    write: bool,
    params: Value,
) -> Result<ChannelReply, RuntimeError> {
    use svode_core::project::registry::{self, LastView};
    if write {
        let SetLocalLastView { view } = decode_parameters(params)?;
        if matches!(view, LastView::Unknown(_)) {
            return Err(RuntimeError::AddressDenied);
        }
        tokio::task::spawn_blocking(move || {
            if let LastView::Project { project_id } = &view {
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                if lifecycle.startup_gate().is_some_and(|gate| {
                    !gate.allows_project(&runtime.local_project_address(project_id.clone()))
                }) {
                    return Err(RuntimeError::AddressDenied);
                }
                runtime
                    .resolve_project(&runtime.local_project_address(project_id.clone()))
                    .map_err(|_| RuntimeError::AddressDenied)?;
            }
            registry::set_last_view(runtime.config_dir(), view)
                .map_err(AppError::from)
                .map_err(RuntimeError::from)
        })
        .await
        .map_err(|_| RuntimeError::RuntimeUnavailable)??;
        return project_reply(()).await;
    }
    let _: ListParameters = decode_parameters(params)?;
    let view = read_catalogue(runtime, Some(lifecycle), |_, _, registry| {
        Ok(LocalLastView {
            last_view: registry.last_view,
            last_active: registry.last_active,
        })
    })
    .await?;
    project_reply(view).await
}

/// Existing Home Search operations on a registered project. The index reads
/// and explicit repair use a short RequestSession when the project is unserved.
pub fn registered_search_operation(operation: &str) -> bool {
    matches!(
        operation,
        "get_knowledge_documents" | "list_spaces" | "project_path_exists" | "reindex_project"
    )
}

/// These existing Project-address operations do not need operational project
/// stores. Navigation and Search can update derived metadata under a claim.
pub fn registered_metadata_operation(operation: &str) -> bool {
    operation == "agent_sessions_list_saved"
        || crate::navigation::Operation::lookup(operation).is_some()
        || registered_search_operation(operation)
}

/// The read-only local Interface intentionally has no ProjectSelection
/// authority. Existing owner-device channels keep their original capability.
impl ChannelRegistry {
    pub fn with_project_catalogue(mut self, runtime: Arc<RuntimeHost>) -> Self {
        let lifecycle = self.lifecycle.clone();
        self.push(ChannelCapability {
            capability: Capability::ProjectCatalogue,
            select: crate::registry::OperationMembership::Interface(|name| match name {
                LIST_LOCAL_PROJECTS_OPERATION | LIST_OPERATION | SNAPSHOT_OPERATION => {
                    Some((Scope::Host, Kind::Read))
                }
                _ => None,
            }),
            dispatch: Box::new(move |name, invocation| {
                let runtime = runtime.clone();
                let lifecycle = lifecycle.clone();
                let operation =
                    CatalogueOperation::lookup(name).expect("selected catalogue operation");
                Box::pin(async move {
                    catalogue_reply(runtime, lifecycle, operation, host_parameters(invocation)?)
                        .await
                })
            }),
            routine_outcome: None,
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
        let lifecycle = self.lifecycle.clone();
        self.push(ChannelCapability {
            capability: Capability::ProjectSelection,
            select: crate::registry::OperationMembership::Interface(|name| match name {
                LIST_OPERATION | SNAPSHOT_OPERATION => Some((Scope::Host, Kind::Read)),
                SELECT_OPERATION => Some((Scope::Host, Kind::Create)),
                _ => None,
            }),
            dispatch: Box::new(move |name, invocation| {
                let catalogue = CatalogueOperation::lookup(name);
                let runtime = runtime.clone();
                let lifecycle = lifecycle.clone();
                let open = open.clone();
                Box::pin(async move {
                    let params = host_parameters(invocation)?;
                    if let Some(operation) = catalogue {
                        return catalogue_reply(runtime, lifecycle, operation, params).await;
                    }
                    let selection: ProjectSelection = decode_parameters(params)?;
                    if matches!(&selection, ProjectSelection::Path { path } if !path.is_absolute())
                    {
                        return Err(RuntimeError::AddressDenied);
                    }
                    project_reply(open(selection).await?).await
                })
            }),
            routine_outcome: None,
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

pub(crate) fn catalogue_registry(
    runtime: &RuntimeHost,
    lifecycle: Option<&Lifecycle>,
) -> Result<ProjectRegistry, RuntimeError> {
    catalogue_snapshot(runtime, lifecycle)?.ok_or(RuntimeError::AddressDenied)
}

fn catalogue_snapshot(
    runtime: &RuntimeHost,
    lifecycle: Option<&Lifecycle>,
) -> Result<Option<ProjectRegistry>, RuntimeError> {
    let lifecycle = lifecycle.ok_or(RuntimeError::AddressDenied)?;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(gate) = lifecycle.startup_gate() {
        if !gate.matches_catalogue_host(runtime) {
            return Err(RuntimeError::AddressDenied);
        }
        return gate
            .catalogue_snapshot()
            .map_err(|_| RuntimeError::AddressDenied);
    }
    Ok(Some(runtime.projects().map_err(AppError::from)?))
}

/// Read-only Home and linked-copy projections use one verified registry.
/// A clone may hold the topology scan while waiting for the network, so
/// follow it only when the on-disk addresses have actually diverged.
async fn read_catalogue<T: Send + 'static>(
    runtime: Arc<RuntimeHost>,
    lifecycle: Option<Lifecycle>,
    project: impl FnOnce(&RuntimeHost, Option<&Lifecycle>, ProjectRegistry) -> Result<T, RuntimeError>
    + Clone
    + Send
    + 'static,
) -> Result<T, RuntimeError> {
    let read = || {
        let runtime = runtime.clone();
        let lifecycle = lifecycle.clone();
        let project = project.clone();
        tokio::task::spawn_blocking(move || {
            catalogue_snapshot(&runtime, lifecycle.as_ref())?
                .map(|registry| project(&runtime, lifecycle.as_ref(), registry))
                .transpose()
        })
    };
    if let Some(value) = read()
        .await
        .map_err(|_| RuntimeError::RuntimeUnavailable)??
    {
        return Ok(value);
    }
    // Drop all inventory locks before awaiting the existing topology owner.
    // Recheck the file, owner and published cut. A failed publication
    // cannot authorize interim addresses while the caller rolls back.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(gate) = lifecycle.as_ref().and_then(Lifecycle::startup_gate) {
        let _publication = gate.catalogue_publication().await;
        if let Some(value) = read()
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)??
        {
            return Ok(value);
        }
    }
    Err(RuntimeError::AddressDenied)
}

fn catalogue_rows(
    lifecycle: Option<&Lifecycle>,
    registry: &ProjectRegistry,
    entries: &[RegistryEntry],
) -> Result<Vec<crate::projects::SpaceInfo>, RuntimeError> {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(gate) = lifecycle.and_then(Lifecycle::startup_gate) {
        return gate.catalogue_rows(registry, entries);
    }
    Ok(entries
        .iter()
        .map(crate::project_provisioning::listed_project_info)
        .collect())
}

async fn catalogue_reply(
    runtime: Arc<RuntimeHost>,
    lifecycle: Option<Lifecycle>,
    operation: CatalogueOperation,
    params: Value,
) -> Result<ChannelReply, RuntimeError> {
    match operation {
        CatalogueOperation::LocalList => {
            let _: ListParameters = decode_parameters(params)?;
            let list = read_catalogue(runtime, lifecycle, |_, lifecycle, registry| {
                catalogue_rows(lifecycle, &registry, &registry.spaces)
            })
            .await?;
            project_reply(list).await
        }
        CatalogueOperation::Addresses => {
            let _: ListParameters = decode_parameters(params)?;
            let records = read_catalogue(runtime, lifecycle, |runtime, _, registry| {
                // Include unavailable registrations: copy reconciliation
                // treats an omitted address as confirmed removal.
                Ok::<_, RuntimeError>(
                    registry
                        .spaces
                        .into_iter()
                        .map(|record| KnownProject {
                            address: runtime.local_project_address(record.id),
                            path: record.path,
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .await?;
            project_reply(records).await
        }
        CatalogueOperation::Snapshot => {
            let SnapshotParameters { address } = decode_parameters(params)?;
            if address.machine_id != runtime.identity().machine.id {
                return Err(RuntimeError::AddressDenied);
            }
            let info = read_catalogue(runtime, lifecycle, move |_, lifecycle, registry| {
                let mut entries = registry
                    .spaces
                    .iter()
                    .filter(|entry| entry.id == address.project_id);
                let entry = entries.next().ok_or(RuntimeError::AddressDenied)?;
                if entry.id.is_empty() || entries.next().is_some() {
                    return Err(RuntimeError::AddressDenied);
                }
                catalogue_rows(lifecycle, &registry, std::slice::from_ref(entry))?
                    .pop()
                    .ok_or(RuntimeError::AddressDenied)
            })
            .await?;
            project_reply(info).await
        }
    }
}

fn host_parameters(invocation: Invocation) -> Result<Value, RuntimeError> {
    match invocation {
        Invocation::Channel {
            params, address, ..
        } => {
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
