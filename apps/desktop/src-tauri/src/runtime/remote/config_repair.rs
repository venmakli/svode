//! Explicit conflict repair of one degraded registration. No normal
//! RemoteProject is created and no project capability is made available.
use super::*;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use svode_client::repair::{Action, Repair};
use svode_runtime::git::config_repair::ConfigRepairAction;
use tauri::WebviewWindow;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) fn intent(action: &ConfigRepairAction) -> Action {
    match action {
        ConfigRepairAction::Status => Action::Status,
        ConfigRepairAction::ConflictKinds => Action::ConflictKinds,
        ConfigRepairAction::Resolve { .. } => Action::Resolve,
        ConfigRepairAction::NativePath
        | ConfigRepairAction::ConflictFile
        | ConfigRepairAction::WorkingItem { .. }
        | ConfigRepairAction::InspectionStats { .. } => Action::Read,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) struct RepairOpening {
    host: Arc<local::LocalHostRoute>,
    session: Mutex<Repair>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl RemoteRoutes {
    pub(super) async fn begin_config_repair(
        &self,
        window: &str,
        id: &str,
        path: &str,
        epoch: u64,
    ) -> Result<uuid::Uuid, RuntimeError> {
        let selection = self
            .local_degraded
            .lock()
            .unwrap()
            .get(window)
            .cloned()
            .filter(|source| {
                source.address.project_id == id
                    && source.project.path == path
                    && matches!(
                        source.project.config_unreadable,
                        Some(svode_core::space_config::Unreadable::Conflict)
                    )
            })
            .ok_or(RuntimeError::AddressDenied)?;
        let host = Arc::new(self.local_host(local::LocalHostIntent::JoinOnly).await?);
        if host.native_instance() != selection.instance {
            return Err(RuntimeError::RuntimeRestarted);
        }
        let status = host
            .config_repair(
                &selection.address,
                path,
                &selection.canonical,
                ConfigRepairAction::Status,
            )
            .await?;
        if !host.native_source_current() {
            return Err(RuntimeError::AddressDenied);
        }
        let token = uuid::Uuid::new_v4();
        let mut degraded = self.local_degraded.lock().unwrap();
        let current = degraded
            .get_mut(window)
            .filter(|current| current.generation == selection.generation)
            .ok_or(RuntimeError::AddressDenied)?;
        current.repair = Some(Arc::new(RepairOpening {
            host,
            session: Mutex::new(Repair::open(token, epoch, &status)?),
        }));
        Ok(token)
    }

    pub(super) fn repair_action(
        &self,
        window: &str,
        operation: &str,
        params: &Value,
    ) -> Result<ConfigRepairAction, RuntimeError> {
        let path = self
            .local_degraded
            .lock()
            .unwrap()
            .get(window)
            .ok_or(RuntimeError::AddressDenied)?
            .project
            .path
            .clone();
        decode(svode_client::repair::request(
            operation,
            params,
            &path,
            svode_runtime::git::config_repair::CONFIG_PATH,
        )?)
    }

    pub(super) async fn call_config_repair(
        &self,
        window: &str,
        token: uuid::Uuid,
        epoch: u64,
        action: ConfigRepairAction,
    ) -> Result<Value, RuntimeError> {
        let selection = self
            .local_degraded
            .lock()
            .unwrap()
            .get(window)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        let repair = selection
            .repair
            .as_ref()
            .filter(|opening| opening.session.lock().unwrap().admits(epoch, Some(token)))
            .ok_or(RuntimeError::AddressDenied)?;
        if !repair.host.native_source_current() {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        let intent = intent(&action);
        let cached = repair.session.lock().unwrap().readback(intent)?;
        let result = match cached {
            Some(status) => Ok(status),
            None => {
                repair
                    .host
                    .config_repair(
                        &selection.address,
                        &selection.project.path,
                        &selection.canonical,
                        action,
                    )
                    .await
            }
        };
        let current = self
            .local_degraded
            .lock()
            .unwrap()
            .get(window)
            .is_some_and(|current| {
                current.generation == selection.generation
                    && current
                        .repair
                        .as_ref()
                        .is_some_and(|active| Arc::ptr_eq(active, repair))
            });
        if !current {
            return Err(intent.retired());
        }
        let mut value = result?;
        repair.session.lock().unwrap().finish(intent, &mut value);
        Ok(value)
    }

    /// Only the exact conflict file may be handed to the native revealer
    /// from this repair opening; this does not admit a project route.
    pub(super) async fn native_config_repair<T>(
        &self,
        window: &str,
        owner: &str,
        file: &str,
        epoch: u64,
        effect: impl FnOnce(&Path) -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let selection = self
            .local_degraded
            .lock()
            .unwrap()
            .get(window)
            .cloned()
            .filter(|source| {
                source.project.path == owner
                    && Path::new(file)
                        == Path::new(owner).join(svode_runtime::git::config_repair::CONFIG_PATH)
            })
            .ok_or(RuntimeError::AddressDenied)?;
        let repair = selection
            .repair
            .as_ref()
            .filter(|opening| opening.session.lock().unwrap().admits(epoch, None))
            .ok_or(RuntimeError::AddressDenied)?;
        repair.session.lock().unwrap().readback(Action::Read)?;
        let proof: svode_runtime::content_source::native::NativePathProof = decode(
            repair
                .host
                .config_repair(
                    &selection.address,
                    owner,
                    &selection.canonical,
                    ConfigRepairAction::NativePath,
                )
                .await?,
        )?;
        let degraded = self.local_degraded.lock().unwrap();
        if !degraded.get(window).is_some_and(|current| {
            current.generation == selection.generation
                && current
                    .repair
                    .as_ref()
                    .is_some_and(|opening| Arc::ptr_eq(opening, repair))
        }) || !repair.host.native_source_current()
        {
            return Err(RuntimeError::AddressDenied);
        }
        if proof.path
            != selection
                .canonical
                .join(svode_runtime::git::config_repair::CONFIG_PATH)
        {
            return Err(RuntimeError::AddressDenied);
        }
        effect(proof.require_current()?)
    }

    fn close_config_repair(&self, window: &str, token: uuid::Uuid) {
        if let Some(selection) = self.local_degraded.lock().unwrap().get_mut(window)
            && selection
                .repair
                .as_ref()
                .is_some_and(|repair| repair.session.lock().unwrap().owns(token))
        {
            selection.repair = None;
        }
    }
}

#[tauri::command]
pub(crate) async fn begin_degraded_config_repair(
    window: WebviewWindow,
    project_path: String,
    project_id: String,
) -> Result<uuid::Uuid, RuntimeError> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let epoch = window
            .state::<svode_runtime::content_source::ContentSourceState>()
            .epoch(window.label());
        return window
            .state::<RemoteRoutes>()
            .begin_config_repair(window.label(), &project_id, &project_path, epoch)
            .await;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (window, project_path, project_id);
        Err(RuntimeError::CapabilityUnavailable)
    }
}

#[tauri::command]
pub(crate) async fn degraded_config_repair_call(
    window: WebviewWindow,
    token: uuid::Uuid,
    operation: String,
    params: Value,
) -> Result<Value, RuntimeError> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let epoch = window
            .state::<svode_runtime::content_source::ContentSourceState>()
            .epoch(window.label());
        let routes = window.state::<RemoteRoutes>();
        let action = routes.repair_action(window.label(), &operation, &params)?;
        return routes
            .call_config_repair(window.label(), token, epoch, action)
            .await;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (window, token, operation, params);
        Err(RuntimeError::CapabilityUnavailable)
    }
}

#[tauri::command]
pub(crate) fn end_degraded_config_repair(window: WebviewWindow, token: uuid::Uuid) {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    window
        .state::<RemoteRoutes>()
        .close_config_repair(window.label(), token);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let _ = (window, token);
}
