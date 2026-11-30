//! A project window that uses this installation's separately served runtime.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use svode_agents::identity::SessionKey;
use svode_core::project::registry::RegistryEntry;
use svode_runtime::channel::{ChannelClient, ChannelError, RequestAddress};
use svode_runtime::identity::{ProjectAddress, RuntimeHost};
use svode_runtime::local::{LocalError, LocalOwner, Placement};
use svode_runtime::projects::SpaceInfo;
use svode_runtime::signals::SignalScope;
use svode_runtime::{Address, Capability, OperationRouting, RuntimeError};
use tauri::{AppHandle, Manager};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;

use crate::AppError;
use crate::project_runtime::ProjectClaim;

use super::identity::EmbeddedHost;

mod activity;
mod client;
mod signals;

#[derive(Default)]
pub(crate) struct RemoteRoutes {
    windows: Mutex<HashMap<String, Arc<RemoteProject>>>,
    // Window closure drops the connection, not the admission fence against
    // background work. Only an explicit open can select the embedded owner.
    separate: Mutex<HashMap<PathBuf, PathBuf>>,
}

impl RemoteRoutes {
    pub(super) fn may_route(&self, window: &str, params: &Value) -> bool {
        if self.windows.lock().unwrap().contains_key(window) {
            return true;
        }
        let paths = self.separate.lock().unwrap();
        if paths.is_empty() {
            return false;
        }
        let known = |value: &Value| {
            value.as_str().is_some_and(|value| {
                let path = Path::new(value);
                paths
                    .iter()
                    .any(|(root, canonical)| path.starts_with(root) || path.starts_with(canonical))
            })
        };
        // An addressed request exposes its legacy path as a string or a
        // string set. Avoid re-decoding unrelated embedded payloads.
        params.as_object().is_some_and(|params| {
            params.values().any(|value| {
                known(value)
                    || value
                        .as_array()
                        .is_some_and(|items| items.iter().any(known))
            })
        })
    }

    pub(crate) fn window(&self, label: &str) -> Option<Arc<RemoteProject>> {
        self.windows.lock().unwrap().get(label).cloned()
    }

    pub(crate) fn separate(&self, path: &Path) -> bool {
        self.separate
            .lock()
            .unwrap()
            .iter()
            .any(|(root, canonical)| path.starts_with(root) || path.starts_with(canonical))
    }

    fn remember(&self, path: &Path, canonical: &Path) {
        self.separate
            .lock()
            .unwrap()
            .insert(path.to_owned(), canonical.to_owned());
    }

    pub(crate) fn explicit_embedded(&self, path: &Path) {
        self.separate
            .lock()
            .unwrap()
            .retain(|root, canonical| root != path && canonical != path);
    }

    pub(super) fn for_call(
        &self,
        window: &str,
        address: &Address<'_>,
        operation: OperationRouting,
    ) -> Result<Option<Arc<RemoteProject>>, RuntimeError> {
        let routes = self.windows.lock().unwrap();
        let bound = routes.get(window);
        if let Some(remote) = bound.filter(|remote| remote.matches(address, operation)) {
            return Ok(Some(remote.clone()));
        }
        if self.separate_address(address) {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        Ok(None)
    }

    pub(super) fn separate_address(&self, address: &Address<'_>) -> bool {
        let separate = |path: &str| self.separate(Path::new(path));
        match address {
            Address::Host => false,
            Address::Project(path) => separate(path),
            Address::Space { space, project } | Address::SpaceConfig { space, project } => {
                separate(space) || project.is_some_and(separate)
            }
            Address::AgentWorkdir(path) => self.separate(path),
            Address::DocumentPair { source, target } => separate(source) || separate(target),
            Address::SpaceSet(spaces) => spaces.iter().any(|path| separate(path)),
            Address::ReleaseSpace(space) => space.is_some_and(separate),
        }
    }

    pub(super) fn current(&self, label: &str, remote: &RemoteProject) -> bool {
        let windows = self.windows.lock().unwrap();
        windows
            .get(label)
            .is_some_and(|route| std::ptr::eq(route.as_ref(), remote))
    }

    fn with_current(&self, label: &str, remote: &RemoteProject, action: impl FnOnce()) {
        let windows = self.windows.lock().unwrap();
        if windows
            .get(label)
            .is_some_and(|route| std::ptr::eq(route.as_ref(), remote))
            && remote.live().is_ok()
        {
            action();
        }
    }

    pub(crate) fn bind(&self, label: &str, remote: Arc<RemoteProject>) {
        if let Some(previous) = self.windows.lock().unwrap().insert(label.into(), remote) {
            previous.close();
        }
    }

    pub(crate) fn release_project(&self, project_id: &str) -> bool {
        let mut windows = self.windows.lock().unwrap();
        let before = windows.len();
        windows.retain(|_, remote| {
            if remote.address.project_id == project_id {
                remote.close();
                false
            } else {
                true
            }
        });
        windows.len() != before
    }
}

pub(crate) enum Opening {
    Embedded(ProjectClaim),
    Remote(Arc<RemoteProject>),
}

/// Acquire the embedded claim or authenticate the owner that refused it.
pub(crate) async fn open(app: &AppHandle, entry: &RegistryEntry) -> Result<Opening, AppError> {
    let embedded = app.state::<EmbeddedHost>();
    let identity = embedded.get().await?.clone();
    let owner = embedded.local_owner().await?.clone();
    open_with_owner(identity, owner, entry, Some(&app.state::<RemoteRoutes>())).await
}

async fn open_with_owner(
    identity: Arc<RuntimeHost>,
    owner: LocalOwner,
    entry: &RegistryEntry,
    routes: Option<&RemoteRoutes>,
) -> Result<Opening, AppError> {
    let path = PathBuf::from(&entry.path);
    let probe = path.clone();
    let registry = owner.clone();
    let (canonical, placement) = crate::commands::blocking(move || {
        let canonical = std::fs::canonicalize(probe)?;
        let placement = registry.claim_project(&canonical);
        Ok((canonical, placement))
    })
    .await?;
    match placement {
        Ok(claim) => Ok(Opening::Embedded(claim)),
        Err(LocalError::ProjectOwned(expected)) if expected.placement == Placement::Standalone => {
            if let Some(routes) = routes {
                routes.remember(&path, &canonical);
            }
            let remote = Arc::new(RemoteProject::new(identity, owner, entry, path, canonical));
            remote
                .connect(Some(expected))
                .await
                .map_err(remote_open_error)?;
            Ok(Opening::Remote(remote))
        }
        Err(error) => Err(error.into()),
    }
}

/// Opening a known folder must follow the same placement before scaffold or Git repair.
pub(crate) async fn existing_folder(
    app: &AppHandle,
    path: &Path,
) -> Result<Option<(RegistryEntry, Arc<RemoteProject>)>, AppError> {
    let embedded = app.state::<EmbeddedHost>();
    let identity = embedded.get().await?;
    let owner = embedded.local_owner().await?.clone();
    let probe = path.to_path_buf();
    let config = identity.config_dir().to_path_buf();
    let entry = crate::commands::blocking(move || match owner.project_owner(&probe)? {
        Some(evidence) if evidence.placement == Placement::Standalone => Ok(Some(
            svode_core::project::registry::find_by_path(&config, &probe)?,
        )),
        _ => Ok(None),
    })
    .await?;
    let Some(entry) = entry else { return Ok(None) };
    match open(app, &entry).await? {
        Opening::Remote(remote) => Ok(Some((entry, remote))),
        Opening::Embedded(_) => Err(AppError::General(
            "The project runtime changed during opening".into(),
        )),
    }
}

fn remote_open_error(error: RuntimeError) -> AppError {
    match error {
        RuntimeError::CapabilityUnavailable => AppError::RuntimeCapabilityUnavailable,
        RuntimeError::AddressDenied => {
            AppError::General("The separate runtime does not own this project".into())
        }
        _ => AppError::General(format!("Separate project runtime unavailable: {error:?}")),
    }
}

#[derive(Default)]
struct Connected {
    client: Option<Arc<ChannelClient>>,
    watches: HashMap<String, (RequestAddress, bool)>,
    scopes: HashMap<SignalScope, (RequestAddress, Capability)>,
    catalogs: HashMap<u64, u64>,
    drafts: HashMap<u64, u64>,
    activities: HashMap<u64, JoinHandle<()>>,
    sessions: HashMap<SessionKey, String>,
}

pub(crate) struct RemoteProject {
    /// The same paths that Desktop already issues in project and Space DTOs.
    root: PathBuf,
    canonical: PathBuf,
    address: ProjectAddress,
    identity: Arc<RuntimeHost>,
    owner: LocalOwner,
    stopped: watch::Sender<bool>,
    spaces: Mutex<HashMap<String, String>>,
    state: AsyncMutex<Connected>,
}

impl RemoteProject {
    fn new(
        identity: Arc<RuntimeHost>,
        owner: LocalOwner,
        entry: &RegistryEntry,
        root: PathBuf,
        canonical: PathBuf,
    ) -> Self {
        Self {
            address: identity.local_project_address(entry.id.clone()),
            root,
            canonical,
            identity,
            owner,
            stopped: watch::channel(false).0,
            spaces: Mutex::default(),
            state: AsyncMutex::default(),
        }
    }

    fn close(&self) {
        self.stopped.send_replace(true);
        if let Ok(state) = self.state.try_lock()
            && let Some(client) = &state.client
        {
            client.disconnect();
        }
    }

    fn live(&self) -> Result<(), RuntimeError> {
        if *self.stopped.borrow() {
            Err(RuntimeError::RuntimeUnavailable)
        } else {
            Ok(())
        }
    }

    fn relative<'a>(&self, path: &'a Path) -> Result<&'a Path, RuntimeError> {
        let path = path
            .strip_prefix(&self.root)
            .or_else(|_| path.strip_prefix(&self.canonical))
            .map_err(|_| RuntimeError::AddressDenied)?;
        if path.components().any(|part| part == Component::ParentDir) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(path)
    }

    fn contains(&self, path: &Path) -> bool {
        self.relative(path).is_ok()
    }

    fn is_root(&self, path: &Path) -> bool {
        self.relative(path)
            .is_ok_and(|relative| relative.as_os_str().is_empty())
    }

    fn project_target(&self) -> RequestAddress {
        RequestAddress::Project {
            project: self.address.clone(),
        }
    }

    fn root_target(&self) -> RequestAddress {
        RequestAddress::Space {
            project: self.address.clone(),
            space_id: None,
        }
    }

    fn space_target(&self, path: &Path) -> Result<RequestAddress, RuntimeError> {
        let relative = self.relative(path)?;
        if relative.as_os_str().is_empty() {
            return Ok(self.root_target());
        }
        let path = self.root.join(relative);
        let spaces = self.spaces.lock().unwrap();
        let (id, _) = spaces
            .iter()
            .find(|(_, local)| Path::new(local) == path)
            .ok_or(RuntimeError::AddressDenied)?;
        Ok(RequestAddress::Space {
            project: self.address.clone(),
            space_id: Some(id.clone()),
        })
    }

    fn install_spaces(&self, value: &mut Value) -> Result<(), RuntimeError> {
        let rows = value
            .as_array_mut()
            .ok_or(RuntimeError::RuntimeUnavailable)?;
        let mut spaces = HashMap::new();
        for row in rows {
            let info = decode::<SpaceInfo>(row.clone())?;
            let relative = self.relative(Path::new(&info.path))?;
            let local = self.root.join(relative).to_string_lossy().into_owned();
            row["path"] = json!(local);
            spaces.insert(info.id, local);
        }
        *self.spaces.lock().unwrap() = spaces;
        Ok(())
    }

    pub(super) fn matches(&self, target: &Address<'_>, operation: OperationRouting) -> bool {
        match target {
            Address::Host => operation.capability == Capability::AgentSessions,
            Address::Project(project) => self.contains(Path::new(project)),
            Address::Space { space, project } | Address::SpaceConfig { space, project } => {
                self.contains(Path::new(space))
                    || project.is_some_and(|path| self.contains(Path::new(path)))
            }
            Address::AgentWorkdir(path) => self.contains(path),
            Address::DocumentPair { source, target } => {
                self.contains(Path::new(source)) || self.contains(Path::new(target))
            }
            Address::SpaceSet(spaces) => spaces.iter().any(|path| self.contains(Path::new(path))),
            Address::ReleaseSpace(space) => {
                space.is_some_and(|path| self.contains(Path::new(path)))
            }
        }
    }

    fn require_client(
        &self,
        state: &Connected,
        client: &Arc<ChannelClient>,
    ) -> Result<(), RuntimeError> {
        self.live()?;
        if state
            .client
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, client))
        {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeRestarted)
        }
    }
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, RuntimeError> {
    serde_json::from_value(value).map_err(|error| RuntimeError::InvalidParameters {
        message: error.to_string(),
    })
}

fn channel_error(error: ChannelError) -> RuntimeError {
    match error {
        ChannelError::Operation(error) => error,
        ChannelError::TransferLimit => RuntimeError::TransportBusy,
        error => {
            tracing::debug!(%error, "separate project runtime channel failed");
            RuntimeError::RuntimeUnavailable
        }
    }
}

#[cfg(test)]
mod tests;
