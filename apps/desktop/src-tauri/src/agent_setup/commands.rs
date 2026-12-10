//! Thin native presentation adapter. Host preparation and terminal work
//! are admitted through the retained local installation in Client Only.

use serde_json::{Value, json};
use svode_agents::host::AgentSetupHost;
use svode_core::agent_adapters::AgentAdapterKind;
use svode_runtime::RuntimeError;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use svode_runtime::stream::Stream;
use svode_runtime::terminal::{TerminalManager, TerminalResourcePath, local_sign_in};
use tauri::{AppHandle, Manager, Window, ipc::Channel};
use uuid::Uuid;

use crate::error::AppError;
use crate::runtime::remote::RemoteRoutes;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn renderer_error(error: RuntimeError) -> Value {
    // Keep the previous native operation error vocabulary for Providers.
    match error {
        RuntimeError::Operation { evidence, .. } => evidence,
        RuntimeError::CapabilityUnavailable => json!(AppError::RuntimeCapabilityUnavailable),
        other => json!(other),
    }
}

/// Captured session source, distinct from the artifact window. The raw
/// native sign-in command may use this only on an admitted own-installation
/// linked local source, never on a paired/foreign route.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LinkedSignInSource {
    pub(crate) lease: Uuid,
    pub(crate) project_path: String,
    pub(crate) participant_id: Uuid,
    pub(crate) instance_id: Uuid,
}

/// Opens the agent's own sign-in terminal. No credentials are Svode data.
#[tauri::command]
pub async fn agent_setup_sign_in(
    app: AppHandle,
    window: Window,
    agent: AgentAdapterKind,
    source: Option<LinkedSignInSource>,
) -> Result<Value, Value> {
    let routes = app.state::<RemoteRoutes>();
    if let Some(source) = source {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if routes.is_client_only() {
            return routes
                .start_linked_local_sign_in(&app, window.label(), agent, source)
                .await
                .map(|session| json!(session))
                .map_err(renderer_error);
        }
        let _ = source;
        return Err(json!(AppError::RuntimeCapabilityUnavailable));
    }
    if routes
        .window(window.label())
        .is_some_and(|route| route.is_external())
    {
        return Err(json!(AppError::RuntimeCapabilityUnavailable));
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if routes.is_client_only() {
        return routes
            .start_local_sign_in(window.label(), agent)
            .await
            .map(|session| json!(session))
            .map_err(renderer_error);
    }
    // Compatibility owner until the atomic Desktop cutover, not a fallback
    // from a failed prepared route.
    let setup = app.state::<AgentSetupHost>();
    let (cwd, executable, args) = local_sign_in::plan_sign_in(setup.inner(), agent)
        .await
        .map_err(|error| json!(error))?;
    app.state::<TerminalManager>()
        .spawn_command_shell(crate::terminal::delivery(&app), cwd, &executable, &args)
        .map(|session| json!(session))
        .map_err(|error| json!(error))
}

#[tauri::command]
pub async fn agent_setup_sign_in_attach(
    app: AppHandle,
    window: Window,
    host_instance_id: Uuid,
    pty_id: String,
    after: u64,
    channel: Channel<tauri::ipc::InvokeResponseBody>,
) -> Result<Uuid, RuntimeError> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    return app
        .state::<RemoteRoutes>()
        .attach_local_sign_in(
            window.label(),
            host_instance_id,
            pty_id,
            after,
            Stream::new(move |json| {
                channel
                    .send(tauri::ipc::InvokeResponseBody::Json(json))
                    .is_ok()
            }),
        )
        .await;
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (app, window, host_instance_id, pty_id, after, channel);
        Err(RuntimeError::CapabilityUnavailable)
    }
}

#[tauri::command]
pub fn agent_setup_sign_in_detach(app: AppHandle, window: Window, subscription: Uuid) {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    app.state::<RemoteRoutes>()
        .detach_local_sign_in(window.label(), subscription);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let _ = (app, window, subscription);
}

#[derive(serde::Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum SignInControl {
    Write {
        grant: Uuid,
        data: String,
    },
    Resize {
        grant: Uuid,
        cols: u16,
        rows: u16,
    },
    Close,
    Paths {
        grant: Uuid,
        paths: Vec<String>,
    },
    Resources {
        grant: Uuid,
        resources: Vec<TerminalResourcePath>,
    },
}

#[tauri::command]
pub async fn agent_setup_sign_in_control(
    app: AppHandle,
    host_instance_id: Uuid,
    pty_id: String,
    control: SignInControl,
) -> Result<Value, RuntimeError> {
    let (operation, params) = match control {
        SignInControl::Write { grant, data } => (
            local_sign_in::WRITE,
            json!({"ptyId": pty_id, "grant": grant, "data": data}),
        ),
        SignInControl::Resize { grant, cols, rows } => (
            local_sign_in::RESIZE,
            json!({"ptyId": pty_id, "grant": grant, "cols": cols, "rows": rows}),
        ),
        SignInControl::Close => (local_sign_in::CLOSE, json!({"ptyId": pty_id})),
        SignInControl::Paths { grant, paths } => (
            local_sign_in::PATHS,
            json!({"ptyId": pty_id, "grant": grant, "paths": paths}),
        ),
        SignInControl::Resources { grant, resources } => (
            local_sign_in::RESOURCES,
            json!({"ptyId": pty_id, "grant": grant, "resources": resources}),
        ),
    };
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    return app
        .state::<RemoteRoutes>()
        .call_local_sign_in(host_instance_id, operation, params)
        .await;
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (app, host_instance_id, operation, params);
        Err(RuntimeError::CapabilityUnavailable)
    }
}
