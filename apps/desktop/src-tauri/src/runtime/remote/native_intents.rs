//! Desktop owns only the final same-device OS handoff. Source selection and
//! validation are requests to the admitted host, never a local fallback.
use super::*;
use serde_json::Map;
use svode_runtime::content_source::{
    ContentSourceState,
    native::{NativePathProof, NativeSource},
};
use tauri::WebviewWindow;

impl RemoteRoutes {
    pub(crate) async fn native_source<T>(
        &self,
        label: &str,
        project: Option<&str>,
        source: NativeSource,
        epoch: u64,
        effect: impl FnOnce(&Path) -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let _ = epoch;
        let route = self.window(label);
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if route.is_none()
            && self.is_client_only()
            && let NativeSource::Artifact {
                owner_root,
                canonical_artifact_path,
            } = &source
        {
            return self
                .native_config_repair(label, owner_root, canonical_artifact_path, epoch, effect)
                .await;
        }
        let route = route.ok_or(RuntimeError::AddressDenied)?;
        if !route.is_prepared_local() || project.is_some_and(|path| !route.is_root(Path::new(path)))
        {
            return Err(RuntimeError::AddressDenied);
        }
        route
            .native_observed_path(source, |proof| {
                self.with_current(label, &route, || effect(proof.require_current()?))
                    .ok_or(RuntimeError::AddressDenied)?
            })
            .await
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) async fn native_project<T>(
        &self,
        label: &str,
        project: &str,
        registered_id: Option<&str>,
        effect: impl FnOnce(&Path) -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let selected = self.window(label);
        if let Some(id) = registered_id {
            // Home has an explicit registered row rather than an open route.
            // JoinOnly cannot start an unavailable installation.
            let host = self.local_host(local::LocalHostIntent::JoinOnly).await?;
            let proof = host.native_project_path(id, project).await?;
            return self.publish_content_export(label, selected.as_deref(), || {
                if !host.native_source_current() {
                    return Err(RuntimeError::RuntimeUnavailable);
                }
                effect(proof.require_current()?)
            });
        }
        if selected.is_none() {
            let selection = self
                .local_degraded
                .lock()
                .unwrap()
                .get(label)
                .cloned()
                .filter(|source| source.project.path == project)
                .ok_or(RuntimeError::AddressDenied)?;
            let host = self.local_host(local::LocalHostIntent::JoinOnly).await?;
            if host.native_instance() != selection.instance {
                return Err(RuntimeError::RuntimeRestarted);
            }
            let proof = host
                .native_project_path(&selection.address.project_id, project)
                .await?;
            if proof.path != selection.canonical {
                return Err(RuntimeError::AddressDenied);
            }
            let degraded = self.local_degraded.lock().unwrap();
            if !degraded
                .get(label)
                .is_some_and(|current| current.generation == selection.generation)
                || !host.native_source_current()
            {
                return Err(RuntimeError::AddressDenied);
            }
            return effect(proof.require_current()?);
        }
        let route = selected.ok_or(RuntimeError::AddressDenied)?;
        if !route.is_prepared_local() || !route.is_root(Path::new(project)) {
            return Err(RuntimeError::AddressDenied);
        }
        let client = route.connect(None).await?;
        let snapshot = client
            .call(
                RequestAddress::Host,
                svode_runtime::project_open::SNAPSHOT_OPERATION,
                Map::from_iter([("address".into(), json!(route.address))]),
            )
            .await
            .map_err(channel_error)?;
        let path = snapshot["path"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?;
        let proof: NativePathProof = decode(
            client
                .call(
                    RequestAddress::Host,
                    svode_runtime::project_open::LOCAL_NATIVE_PROJECT_PATH,
                    Map::from_iter([
                        ("address".into(), json!(route.address)),
                        ("expectedPath".into(), json!(path)),
                    ]),
                )
                .await
                .map_err(channel_error)?,
        )?;
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if !matches!(&route.placement, ProjectPlacement::Local { canonical, .. } if canonical == &proof.path)
        {
            return Err(RuntimeError::AddressDenied);
        }
        let state = route.state.lock().await;
        route.require_client(&state, &client)?;
        if client.is_closed() {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        self.with_current(label, &route, || effect(proof.require_current()?))
            .ok_or(RuntimeError::AddressDenied)?
    }
}

impl RemoteProject {
    pub(super) async fn native_observed_path<T>(
        &self,
        source: NativeSource,
        effect: impl FnOnce(NativePathProof) -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        if !self.is_prepared_local() {
            return Err(RuntimeError::AddressDenied);
        }
        let client = self.connect(None).await?;
        let proof = self.native_observed_proof_on(&client, source).await?;
        let state = self.state.lock().await;
        self.require_client(&state, &client)?;
        if client.is_closed() {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        effect(proof)
    }

    /// An existing viewer lease may request a path proof only on its own
    /// authenticated channel. No reconnect or alternate source selection.
    pub(super) async fn native_observed_proof_on(
        &self,
        client: &Arc<ChannelClient>,
        source: NativeSource,
    ) -> Result<NativePathProof, RuntimeError> {
        if !self.is_prepared_local() {
            return Err(RuntimeError::AddressDenied);
        }
        self.require_client(&*self.state.lock().await, client)?;
        if client.is_closed() {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        let proof = decode(
            client
                .call(
                    self.project_target(),
                    "content_source_native_path",
                    Map::from_iter([("source".into(), json!(source))]),
                )
                .await
                .map_err(channel_error)?,
        )?;
        self.require_client(&*self.state.lock().await, client)?;
        if client.is_closed() {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        Ok(proof)
    }

    pub(super) async fn native_issued_path(
        &self,
        token: &str,
        session: bool,
    ) -> Result<NativePathProof, RuntimeError> {
        if !self.is_prepared_local() {
            return Err(RuntimeError::AddressDenied);
        }
        let binding = self
            .content_sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|binding| binding.session == session && !binding.web)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        self.ensure_content_binding_current(token, &binding.client)
            .await?;
        let proof = decode(
            binding
                .client
                .call(
                    self.project_target(),
                    "content_source_native_path",
                    Map::from_iter([(
                        "source".into(),
                        json!(NativeSource::Issued {
                            capability_token: token.into()
                        }),
                    )]),
                )
                .await
                .map_err(channel_error)?,
        )?;
        self.ensure_content_binding_current(token, &binding.client)
            .await?;
        Ok(proof)
    }
}

#[derive(serde::Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum SessionNativeAction {
    List,
    Open { app_id: Option<String> },
    Reveal,
}

#[tauri::command]
pub(crate) async fn session_native_external(
    window: WebviewWindow,
    capability_token: String,
    action: SessionNativeAction,
) -> Result<Value, RuntimeError> {
    let app = window.app_handle();
    let binding = window
        .state::<RemoteRoutes>()
        .session_content
        .get(window.label(), &capability_token)?
        .ok_or(RuntimeError::AddressDenied)?;
    binding
        .native_effect(app, |path| match action {
            SessionNativeAction::List => {
                serde_json::to_value(crate::external_apps::file_apps(path))
                    .map_err(|_| RuntimeError::AddressDenied)
            }
            SessionNativeAction::Open { app_id } => {
                crate::external_apps::open_file(app, path, app_id.as_deref())
                    .map(|_| Value::Null)
                    .map_err(|_| {
                        RuntimeError::from(AppError::General("Could not open source".into()))
                    })
            }
            SessionNativeAction::Reveal => crate::external_apps::reveal_file(path)
                .map(|_| Value::Null)
                .map_err(|_| {
                    RuntimeError::from(AppError::General("Could not reveal source".into()))
                }),
        })
        .await
}

pub(crate) fn prepared(window: &WebviewWindow) -> bool {
    window.state::<RemoteRoutes>().is_client_only()
}

/// Compatibility stays dormant beside the prepared client. It may never
/// execute an external project's path even when local spellings coincide.
pub(crate) fn require_legacy(window: &WebviewWindow, paths: &[&str]) -> Result<(), RuntimeError> {
    let routes = window.state::<RemoteRoutes>();
    if routes.is_client_only()
        || routes
            .window(window.label())
            .is_some_and(|route| route.is_external())
        || paths
            .iter()
            .any(|path| crate::runtime::copy_address::is_remote_key(path))
    {
        Err(RuntimeError::AddressDenied)
    } else {
        Ok(())
    }
}

pub(crate) async fn source_effect<T>(
    window: &WebviewWindow,
    project: Option<&str>,
    source: NativeSource,
    effect: impl FnOnce(&Path) -> Result<T, RuntimeError>,
) -> Result<T, RuntimeError> {
    let sources = window.state::<ContentSourceState>();
    let epoch = sources.epoch(window.label());
    window
        .state::<RemoteRoutes>()
        .native_source(window.label(), project, source, epoch, |path| {
            sources.with_current_epoch(window.label(), epoch, || effect(path))
        })
        .await
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) async fn project_effect<T>(
    window: &WebviewWindow,
    project: &str,
    registered_id: Option<&str>,
    effect: impl FnOnce(&Path) -> Result<T, RuntimeError>,
) -> Result<T, RuntimeError> {
    let sources = window.state::<ContentSourceState>();
    let epoch = sources.epoch(window.label());
    window
        .state::<RemoteRoutes>()
        .native_project(window.label(), project, registered_id, |path| {
            sources.with_current_epoch(window.label(), epoch, || effect(path))
        })
        .await
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) async fn project_effect<T>(
    _window: &WebviewWindow,
    _project: &str,
    _registered_id: Option<&str>,
    _effect: impl FnOnce(&Path) -> Result<T, RuntimeError>,
) -> Result<T, RuntimeError> {
    Err(RuntimeError::CapabilityUnavailable)
}

pub(crate) fn native_app_error(error: RuntimeError) -> AppError {
    if let RuntimeError::Operation { evidence, .. } = &error
        && let Some(message) = evidence["message"].as_str()
    {
        return AppError::General(message.to_owned());
    }
    AppError::RuntimeCapabilityUnavailable
}
