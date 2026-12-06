//! Exact Desktop delivery binding for a personal session's issued source.
//! ContentSourceState/RemoteProject remain the file and channel owners; this
//! index only routes a token to the admitted source, never searches hosts.
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use svode_agents::identity::SessionKey;
use svode_runtime::{
    RuntimeError,
    agent_sessions::CatalogOwner,
    content_source::{
        ContentSourceOperations, ContentSourceState, range::ReadWindow,
        session::SessionSourceReference,
    },
    identity::RuntimeHost,
};
use tauri::{AppHandle, Manager};
use tokio::{io::AsyncWrite, sync::watch};
use uuid::Uuid;

use super::{RemoteProject, RemoteRoutes, linked_sessions::Lease};
use crate::{
    app_windows::AppWindowState,
    content_export::{ExportExtent, copy_guarded, export_windows, source_changed},
    runtime::{LocalRuntime, identity::EmbeddedHost},
};

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase", deny_unknown_fields)]
pub(crate) enum SessionContentRequest {
    #[serde(rename = "session_content_issue")]
    Issue {
        project_path: String,
        session: SessionKey,
        reference: SessionSourceReference,
        lease: Option<Uuid>,
        expected_participant: Option<Uuid>,
    },
    #[serde(rename = "session_content_html_preview")]
    HtmlPreview {
        project_path: String,
        session: SessionKey,
        reference: SessionSourceReference,
        lease: Option<Uuid>,
        expected_participant: Option<Uuid>,
    },
    #[serde(rename = "session_content_native_open")]
    NativeOpen {
        project_path: String,
        session: SessionKey,
        reference: SessionSourceReference,
        lease: Option<Uuid>,
        expected_participant: Option<Uuid>,
    },
    #[serde(rename = "session_content_validate")]
    Validate { capability_token: String },
    #[serde(rename = "session_content_revoke")]
    Revoke { capability_token: String },
}

#[derive(Clone)]
enum Placement {
    Remote(Arc<RemoteProject>),
    Embedded {
        project: PathBuf,
        consumer: String,
        epoch: u64,
        private: bool,
    },
}

/// Reused by all session-source delivery profiles. It identifies the source
/// placement and the originating window's current admission, even when
/// the artifact window is bound to a different linked copy.
#[derive(Clone)]
pub(crate) struct SessionSourceRoute {
    // Only compatibility embedded/linked placement needs the old host.
    legacy_host: Option<Arc<RuntimeHost>>,
    label: String,
    window: String,
    epoch: u64,
    owner: CatalogOwner,
    lease: Option<Arc<Lease>>,
    placement: Placement,
}

/// Select the exact window route before consulting any compatibility owner.
/// A host-only window has no embedded fallback, including a degraded or
/// retired binding. A linked lease uses its separately admitted route.
pub(super) fn bound_session_source_route(
    routes: &RemoteRoutes,
    window: &str,
    copy_session: Option<u64>,
    project_path: &str,
) -> Result<Option<Arc<RemoteProject>>, RuntimeError> {
    if let Some(route) = routes.window(window) {
        if route.root_key() != project_path || route.copy_session() != copy_session {
            return Err(RuntimeError::AddressDenied);
        }
        return Ok(Some(route));
    }
    if routes.is_client_only()
        || copy_session.is_some()
        || crate::runtime::copy_address::is_remote_key(project_path)
        || routes.separate(Path::new(project_path))
    {
        return Err(RuntimeError::AddressDenied);
    }
    Ok(None)
}

impl SessionSourceRoute {
    pub(crate) async fn admit(
        app: &AppHandle,
        label: &str,
        window: &str,
        epoch: u64,
        copy_session: Option<u64>,
        project_path: &str,
        lease: Option<Uuid>,
        expected_participant: Option<Uuid>,
    ) -> Result<Self, RuntimeError> {
        let routes = app.state::<RemoteRoutes>();
        let (placement, owner, lease, legacy_host) = if let Some(id) = lease {
            // Linked local/external lease admission moves as a whole in
            // 7.4d.1, not by consulting the embedded registry in Client Only.
            if routes.is_client_only() {
                return Err(RuntimeError::CapabilityUnavailable);
            }
            let host = app.state::<EmbeddedHost>().get().await?.clone();
            let lease = routes
                .linked
                .admit_session_source(app, &host, window, id, project_path)
                .await?;
            let owner = lease.owner().ok_or(RuntimeError::AddressDenied)?;
            let placement = if let Some(remote) = lease.remote() {
                Placement::Remote(remote.clone())
            } else {
                let project = lease
                    .embedded_root()
                    .ok_or(RuntimeError::AddressDenied)?
                    .to_owned();
                let consumer = lease.consumer().to_owned();
                let epoch = app.state::<ContentSourceState>().epoch(&consumer);
                Placement::Embedded {
                    project,
                    consumer,
                    epoch,
                    private: false,
                }
            };
            (placement, owner, Some(lease), Some(host))
        } else if let Some(remote) =
            bound_session_source_route(&routes, window, copy_session, project_path)?
        {
            let client = remote.connect(None).await?;
            let owner = remote.agent_owner(&client);
            (Placement::Remote(remote), owner, None, None)
        } else {
            let host = app.state::<EmbeddedHost>().get().await?.clone();
            let project = Path::new(project_path)
                .canonicalize()
                .map_err(|_| RuntimeError::AddressDenied)?;
            if !app
                .state::<AppWindowState>()
                .admits_content_project(&host, window, &project)
            {
                return Err(RuntimeError::AddressDenied);
            }
            let consumer = format!("session-source:{}", Uuid::new_v4());
            let consumer_epoch = app.state::<ContentSourceState>().epoch(&consumer);
            (
                Placement::Embedded {
                    project,
                    consumer,
                    epoch: consumer_epoch,
                    private: true,
                },
                CatalogOwner::for_host(&host),
                None,
                Some(host),
            )
        };
        if (lease.is_some() && expected_participant.is_none())
            || expected_participant.is_some_and(|participant| participant != owner.participant_id)
        {
            return Err(RuntimeError::AddressDenied);
        }
        let route = Self {
            legacy_host,
            label: label.into(),
            window: window.into(),
            epoch,
            owner,
            lease,
            placement,
        };
        route.current(app)?;
        Ok(route)
    }

    fn legacy_host(&self) -> Result<&Arc<RuntimeHost>, RuntimeError> {
        self.legacy_host.as_ref().ok_or(RuntimeError::AddressDenied)
    }

    pub(crate) fn current(&self, app: &AppHandle) -> Result<(), RuntimeError> {
        if app.get_webview_window(&self.label).is_none()
            || app.state::<ContentSourceState>().epoch(&self.label) != self.epoch
        {
            return Err(RuntimeError::AddressDenied);
        }
        let routes = app.state::<RemoteRoutes>();
        if let Some(lease) = &self.lease {
            return if routes
                .linked
                .source_current(app, self.legacy_host()?, lease, self.owner)
            {
                Ok(())
            } else {
                Err(RuntimeError::AddressDenied)
            };
        }
        match &self.placement {
            Placement::Remote(route) => {
                let id = if route.is_external() {
                    route.root_key()
                } else {
                    route.address.project_id.clone()
                };
                if routes.current(&self.window, route)
                    && app
                        .state::<AppWindowState>()
                        .bound_project_id(&self.window)
                        .as_deref()
                        == Some(id.as_str())
                {
                    route.live()
                } else {
                    Err(RuntimeError::AddressDenied)
                }
            }
            Placement::Embedded { project, .. } => {
                if !routes.is_client_only()
                    && routes.window(&self.window).is_none()
                    && app.state::<AppWindowState>().admits_content_project(
                        self.legacy_host()?,
                        &self.window,
                        project,
                    )
                    && self.owner == CatalogOwner::for_host(self.legacy_host()?)
                {
                    Ok(())
                } else {
                    Err(RuntimeError::AddressDenied)
                }
            }
        }
    }

    async fn issue(
        &self,
        app: &AppHandle,
        session: SessionKey,
        reference: SessionSourceReference,
    ) -> Result<Value, RuntimeError> {
        self.current(app)?;
        match &self.placement {
            Placement::Remote(route) => {
                route
                    .call(
                        "content_source_session_issue",
                        json!({
                            "projectPath":route.root_key(),"session":session,"reference":reference,
                            "expectedParticipant":self.owner.participant_id
                        }),
                        None,
                    )
                    .await
            }
            Placement::Embedded {
                project,
                consumer,
                epoch,
                ..
            } => {
                let window = self
                    .lease
                    .as_ref()
                    .map_or(self.window.as_str(), |lease| lease.consumer());
                let host =
                    LocalRuntime::for_import(app, self.legacy_host()?, consumer, window, *epoch);
                let descriptor = host
                    .content_source_session_issue(
                        project.to_string_lossy().into_owned(),
                        session,
                        reference,
                        self.owner.participant_id,
                    )
                    .await?;
                serde_json::to_value(descriptor).map_err(|error| RuntimeError::ResponseEncoding {
                    message: error.to_string(),
                })
            }
        }
    }
    async fn html_preview(
        &self,
        app: &AppHandle,
        session: SessionKey,
        reference: SessionSourceReference,
    ) -> Result<Value, RuntimeError> {
        self.current(app)?;
        let value = match &self.placement {
            Placement::Remote(route)=>route.call("content_source_session_html_preview",json!({"projectPath":route.root_key(),"session":session,"reference":reference,"expectedParticipant":self.owner.participant_id}),None).await?,
            Placement::Embedded{project,consumer,epoch,..}=>{
                let window=self.lease.as_ref().map_or(self.window.as_str(),|lease|lease.consumer());
                let host=LocalRuntime::for_import(app,self.legacy_host()?,consumer,window,*epoch);
                json!(host.content_source_session_html_preview(project.to_string_lossy().into_owned(),session,reference,self.owner.participant_id).await?)
            }
        };
        self.current(app)?;
        Ok(value)
    }

    /// A deliberate native open may use an exact observation which cannot be
    /// previewed. The same route and epoch remain fixed through the handoff,
    /// and only the same-device authenticated host can issue its proof.
    async fn native_open(
        &self,
        app: &AppHandle,
        session: SessionKey,
        reference: SessionSourceReference,
    ) -> Result<Value, RuntimeError> {
        self.current(app)?;
        let Placement::Remote(route) = &self.placement else {
            return Err(RuntimeError::AddressDenied);
        };
        route
            .native_observed_path(
                svode_runtime::content_source::native::NativeSource::SessionFile {
                    session,
                    reference,
                    expected_participant: self.owner.participant_id,
                },
                |proof| {
                    self.with_current(app, || {
                        app.state::<ContentSourceState>().with_current_epoch(
                            &self.label,
                            self.epoch,
                            || {
                                crate::external_apps::open_file(app, proof.require_current()?, None)
                                    .map(|_| Value::Null)
                                    .map_err(|_| {
                                        RuntimeError::from(crate::AppError::General(
                                            "Could not open source".into(),
                                        ))
                                    })
                            },
                        )
                    })
                },
            )
            .await
    }

    pub(crate) fn web_remote(&self) -> Option<Arc<RemoteProject>> {
        match &self.placement {
            Placement::Remote(route) => Some(route.clone()),
            _ => None,
        }
    }
    pub(crate) fn web_embedded(&self) -> Option<(&Path, &str)> {
        match &self.placement {
            Placement::Embedded {
                project, consumer, ..
            } => Some((project, consumer)),
            _ => None,
        }
    }

    pub(crate) async fn issue_web(
        &self,
        app: &AppHandle,
        session: SessionKey,
        reference: SessionSourceReference,
    ) -> Result<svode_runtime::content_source::web::WebSourceDescriptor, RuntimeError> {
        use svode_runtime::content_source::{ContentSourceHost, session::SessionSourceProof};
        self.current(app)?;
        let descriptor = match &self.placement {
            Placement::Remote(route) => {
                let result = route.call("content_source_session_web_issue", json!({"projectPath":route.root_key(),"session":session,"reference":reference,"expectedParticipant":self.owner.participant_id}), None).await;
                let result = match result {
                    Err(RuntimeError::InvalidParameters { .. }) => {
                        Err(RuntimeError::CapabilityUnavailable)
                    }
                    result => result,
                };
                let value = route
                    .describe_action_error(result, app.package_info())
                    .await?;
                let token = value["capabilityToken"]
                    .as_str()
                    .ok_or(RuntimeError::AddressDenied)?
                    .to_owned();
                let descriptor = serde_json::from_value(value).map_err(|_| {
                    route.release_content_token(&token);
                    RuntimeError::AddressDenied
                })?;
                if let Some(lease) = &self.lease {
                    lease.follow_web_signals(
                        app,
                        self.legacy_host()?,
                        &self.label,
                        route.session_web_client(&token)?,
                    );
                }
                descriptor
            }
            Placement::Embedded {
                project,
                consumer,
                epoch,
                ..
            } => {
                let window = self
                    .lease
                    .as_ref()
                    .map_or(self.window.as_str(), |lease| lease.consumer());
                let host =
                    LocalRuntime::for_import(app, self.legacy_host()?, consumer, window, *epoch);
                // Same exact owner/provenance as ordinary session files; only
                // delivery selects the isolated HTML profile.
                let proof = SessionSourceProof::admit(&host, project, session, reference).await?;
                if !host.admits_session_source_project(project) {
                    return Err(RuntimeError::AddressDenied);
                }
                app.state::<ContentSourceState>().issue_session_web(
                    consumer,
                    *epoch,
                    proof,
                    crate::runtime::web_viewport::notifier(app, &self.label),
                )?
            }
        };
        if let Err(error) = self.current(app) {
            self.release_web(app, &descriptor.capability_token);
            return Err(error);
        }
        Ok(descriptor)
    }

    pub(crate) fn release_web(&self, app: &AppHandle, token: &str) {
        app.state::<RemoteRoutes>()
            .session_content
            .retire_web(app, token);
        self.release(app, token);
    }

    /// Only an already-held web endpoint can issue its exact raw revision.
    pub(crate) async fn issue_web_raw(
        &self,
        app: &AppHandle,
        web: &str,
    ) -> Result<Value, RuntimeError> {
        self.current(app)?;
        let value = match &self.placement {
            Placement::Remote(route) => route.session_web_raw(web).await?,
            Placement::Embedded {
                project,
                consumer,
                epoch,
                ..
            } => serde_json::to_value(
                app.state::<ContentSourceState>()
                    .issue_session_web_raw(consumer, project, web, *epoch)?,
            )
            .map_err(|_| RuntimeError::AddressDenied)?,
        };
        let mut route = self.clone();
        // Raw siblings borrow the web opening. Revoking one raw revision
        // must not retire its private consumer and the parent viewport.
        if let Placement::Embedded { private, .. } = &mut route.placement {
            *private = false;
        }
        app.state::<RemoteRoutes>().session_content.register(
            app,
            route,
            value,
            Some(web.to_owned()),
        )
    }

    fn release(&self, app: &AppHandle, token: &str) {
        match &self.placement {
            Placement::Remote(route) => route.release_content_token(token),
            Placement::Embedded {
                project,
                consumer,
                private,
                ..
            } => {
                let sources = app.state::<ContentSourceState>();
                sources.revoke(consumer, project, token);
                if *private {
                    sources.retire_channel(consumer);
                }
            }
        }
    }

    /// The actual linked membership/owner or window binding stays fixed
    /// through the final synchronous device publication.
    fn with_current<T>(
        &self,
        app: &AppHandle,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        self.current(app)?;
        let routes = app.state::<RemoteRoutes>();
        if let Some(lease) = &self.lease {
            return routes.linked.with_current_source(
                app,
                self.legacy_host()?,
                lease,
                self.owner,
                action,
            );
        }
        match &self.placement {
            Placement::Remote(route) => {
                let id = if route.is_external() {
                    route.root_key()
                } else {
                    route.address.project_id.clone()
                };
                routes.publish_content_export(&self.window, Some(route), || {
                    app.state::<AppWindowState>()
                        .with_bound_project(&self.window, &id, action)
                })
            }
            Placement::Embedded { project, .. } => {
                routes.publish_content_export(&self.window, None, || {
                    app.state::<AppWindowState>().with_content_project(
                        self.legacy_host()?,
                        &self.window,
                        project,
                        action,
                    )
                })
            }
        }
    }
}

pub(crate) struct SessionContentBinding {
    route: SessionSourceRoute,
    token: String,
    web_parent: Option<String>,
    retired: watch::Sender<bool>,
}

impl SessionContentBinding {
    pub(crate) fn current(&self, app: &AppHandle) -> Result<(), RuntimeError> {
        if *self.retired.borrow() || !app.state::<RemoteRoutes>().session_content.contains(self) {
            return Err(RuntimeError::AddressDenied);
        }
        self.route.current(app)
    }
    fn close(&self, app: &AppHandle) {
        self.retired.send_replace(true);
        self.route.release(app, &self.token);
    }

    pub(crate) async fn validate(&self, app: &AppHandle) -> Result<(), RuntimeError> {
        self.current(app)?;
        let result = match &self.route.placement {
            Placement::Remote(route) => route.validate_session_content(&self.token).await,
            Placement::Embedded {
                project, consumer, ..
            } => app
                .state::<ContentSourceState>()
                .validate(consumer, project, &self.token),
        };
        self.current(app)?;
        result
    }

    pub(crate) async fn read(
        &self,
        app: &AppHandle,
        head: bool,
        range: Option<&str>,
    ) -> Result<(String, ReadWindow, Vec<u8>), RuntimeError> {
        self.current(app)?;
        let mut retired = self.retired.subscribe();
        let read = async {
            match &self.route.placement {
                Placement::Remote(route) => {
                    route.read_session_content(&self.token, head, range).await
                }
                Placement::Embedded {
                    project, consumer, ..
                } => {
                    crate::content_bridge::read_embedded(
                        &app.state::<ContentSourceState>(),
                        consumer,
                        project,
                        &self.token,
                        head,
                        range,
                    )
                    .await
                }
            }
        };
        let result = tokio::select! {biased;
            _=retired.wait_for(|retired|*retired)=>Err(RuntimeError::AddressDenied),
            result=read=>result,
        };
        self.current(app)?;
        result
    }

    pub(crate) async fn extent(&self, app: &AppHandle) -> Result<ExportExtent, RuntimeError> {
        self.current(app)?;
        if let Some(lease) = &self.route.lease {
            app.state::<RemoteRoutes>()
                .linked
                .admit_session_source(
                    app,
                    self.route.legacy_host()?,
                    &self.route.window,
                    lease.id(),
                    &lease.root(),
                )
                .await?;
            self.current(app)?;
        }
        let result = match &self.route.placement {
            Placement::Remote(route) => route.session_export_extent(&self.token).await?,
            Placement::Embedded {
                project, consumer, ..
            } => {
                let facts =
                    app.state::<ContentSourceState>()
                        .metadata(consumer, project, &self.token)?;
                ExportExtent {
                    length: facts.size(),
                    playback: facts.playback(),
                }
            }
        };
        self.current(app)?;
        Ok(result)
    }

    pub(crate) async fn write_export(
        &self,
        app: &AppHandle,
        extent: ExportExtent,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), RuntimeError> {
        if self.extent(app).await? != extent {
            return Err(source_changed());
        }
        let mut retired = self.retired.subscribe();
        let write = async {
            match &self.route.placement {
                Placement::Remote(route) => {
                    route
                        .write_session_export(&self.token, extent, writer)
                        .await
                }
                Placement::Embedded {
                    project, consumer, ..
                } => {
                    let state = app.state::<ContentSourceState>();
                    for window in export_windows(extent) {
                        self.current(app)?;
                        let mut file = if window.partial {
                            state.open_range(
                                consumer,
                                project,
                                &self.token,
                                window.offset,
                                window.length,
                            )?
                        } else {
                            state.open(consumer, project, &self.token)?
                        };
                        if file.length() != window.length {
                            return Err(source_changed());
                        }
                        let cancelled = file.cancelled();
                        let written = tokio::select! {biased;
                            _=cancelled=>return Err(source_changed()),
                            result=copy_guarded(&mut file,writer)=>result?,
                        };
                        if written != window.length {
                            return Err(source_changed());
                        }
                    }
                    Ok(())
                }
            }
        };
        tokio::select! {biased;
            _=retired.wait_for(|retired|*retired)=>Err(RuntimeError::AddressDenied),
            result=write=>result,
        }?;
        if self.extent(app).await? != extent {
            return Err(source_changed());
        }
        Ok(())
    }

    pub(super) async fn native_effect<T>(
        &self,
        app: &AppHandle,
        effect: impl FnOnce(&Path) -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        self.current(app)?;
        let Placement::Remote(route) = &self.route.placement else {
            return Err(RuntimeError::AddressDenied);
        };
        let proof = route.native_issued_path(&self.token, true).await?;
        self.publish_export(app, || effect(proof.require_current()?))
    }

    pub(crate) fn publish_export<T>(
        &self,
        app: &AppHandle,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        self.route.with_current(app, || {
            app.state::<RemoteRoutes>()
                .session_content
                .with_current(self, || match &self.route.placement {
                    Placement::Remote(route) => app
                        .state::<ContentSourceState>()
                        .with_current_epoch(&self.route.label, self.route.epoch, || {
                            route.publish_session_export(&self.token, action)
                        }),
                    Placement::Embedded {
                        project,
                        consumer,
                        epoch,
                        ..
                    } => app.state::<ContentSourceState>().with_current_file_at(
                        (consumer, *epoch),
                        project,
                        &self.token,
                        Some((&self.route.label, self.route.epoch)),
                        action,
                    ),
                })
        })
    }
}

#[derive(Default)]
pub(crate) struct SessionContentRoutes(Mutex<HashMap<String, Arc<SessionContentBinding>>>);
impl SessionContentRoutes {
    pub(crate) fn get(
        &self,
        label: &str,
        token: &str,
    ) -> Result<Option<Arc<SessionContentBinding>>, RuntimeError> {
        let bindings = self.0.lock().unwrap();
        match bindings.get(token) {
            Some(binding) if binding.route.label == label => Ok(Some(binding.clone())),
            Some(_) => Err(RuntimeError::AddressDenied),
            None => Ok(None),
        }
    }
    fn contains(&self, binding: &SessionContentBinding) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(&binding.token)
            .is_some_and(|current| std::ptr::eq(current.as_ref(), binding))
    }
    fn with_current<T>(
        &self,
        binding: &SessionContentBinding,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let bindings = self.0.lock().unwrap();
        if *binding.retired.borrow()
            || !bindings
                .get(&binding.token)
                .is_some_and(|current| std::ptr::eq(current.as_ref(), binding))
        {
            return Err(RuntimeError::AddressDenied);
        }
        action()
    }
    fn retire(&self, app: &AppHandle, matches: impl Fn(&SessionContentBinding) -> bool) {
        let removed = {
            let mut bindings = self.0.lock().unwrap();
            let ids = bindings
                .iter()
                .filter(|(_, binding)| matches(binding))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|id| bindings.remove(&id))
                .collect::<Vec<_>>()
        };
        for binding in removed {
            binding.close(app);
        }
    }
    pub(crate) fn release_token(&self, app: &AppHandle, label: &str, token: &str) {
        if let Ok(Some(binding)) = self.get(label, token) {
            self.retire(app, |current| std::ptr::eq(current, binding.as_ref()));
        }
    }
    fn retire_web(&self, app: &AppHandle, parent: &str) {
        self.retire(app, |binding| binding.web_parent.as_deref() == Some(parent));
    }
    fn register(
        &self,
        app: &AppHandle,
        route: SessionSourceRoute,
        mut value: Value,
        web_parent: Option<String>,
    ) -> Result<Value, RuntimeError> {
        let token = value["capabilityToken"]
            .as_str()
            .filter(|token| token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or(RuntimeError::AddressDenied)?
            .to_owned();
        if let Err(error) = route.current(app) {
            route.release(app, &token);
            return Err(error);
        }
        value["nativeOpen"] = json!(
            matches!(&route.placement, Placement::Remote(remote) if remote.is_prepared_local())
        );
        let binding = Arc::new(SessionContentBinding {
            route,
            token: token.clone(),
            web_parent,
            retired: watch::channel(false).0,
        });
        {
            let mut bindings = self.0.lock().unwrap();
            if bindings.contains_key(&token) {
                binding.close(app);
                return Err(RuntimeError::AddressDenied);
            }
            bindings.insert(token.clone(), binding.clone());
        }
        if let Err(error) = binding.current(app) {
            self.retire(app, |current| std::ptr::eq(current, binding.as_ref()));
            return Err(error);
        }
        Ok(value)
    }
    pub(super) fn retire_lease(&self, app: &AppHandle, lease: Uuid) {
        self.retire(app, |binding| {
            binding
                .route
                .lease
                .as_ref()
                .is_some_and(|entry| entry.id() == lease)
        });
    }
    pub(super) fn retire_window(&self, app: &AppHandle, window: &str) {
        self.retire(app, |binding| binding.route.window == window);
    }
}

impl SessionContentRequest {
    pub(in crate::runtime) async fn handle(
        self,
        app: &AppHandle,
        label: &str,
        window: &str,
        copy_session: Option<u64>,
        epoch: u64,
    ) -> Result<Value, RuntimeError> {
        let routes = app.state::<RemoteRoutes>();
        match self {
            Self::Issue {
                project_path,
                session,
                reference,
                lease,
                expected_participant,
            } => {
                let route = SessionSourceRoute::admit(
                    app,
                    label,
                    window,
                    epoch,
                    copy_session,
                    &project_path,
                    lease,
                    expected_participant,
                )
                .await?;
                let value = route.issue(app, session, reference).await?;
                routes.session_content.register(app, route, value, None)
            }
            Self::HtmlPreview {
                project_path,
                session,
                reference,
                lease,
                expected_participant,
            } => {
                let route = SessionSourceRoute::admit(
                    app,
                    label,
                    window,
                    epoch,
                    copy_session,
                    &project_path,
                    lease,
                    expected_participant,
                )
                .await?;
                route.html_preview(app, session, reference).await
            }
            Self::NativeOpen {
                project_path,
                session,
                reference,
                lease,
                expected_participant,
            } => {
                let route = SessionSourceRoute::admit(
                    app,
                    label,
                    window,
                    epoch,
                    copy_session,
                    &project_path,
                    lease,
                    expected_participant,
                )
                .await?;
                route.native_open(app, session, reference).await
            }
            Self::Validate { capability_token } => {
                routes
                    .session_content
                    .get(label, &capability_token)?
                    .ok_or(RuntimeError::AddressDenied)?
                    .validate(app)
                    .await?;
                Ok(Value::Null)
            }
            Self::Revoke { capability_token } => {
                if let Some(binding) = routes.session_content.get(label, &capability_token)? {
                    routes
                        .session_content
                        .retire(app, |current| std::ptr::eq(current, binding.as_ref()));
                }
                Ok(Value::Null)
            }
        }
    }
}
