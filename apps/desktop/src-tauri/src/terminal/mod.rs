pub mod commands;

use std::path::Path;
use std::sync::Arc;

use svode_runtime::lifecycle::WorkLease;
use svode_runtime::terminal::{
    TerminalClient, TerminalEvent, TerminalHost, TerminalManager, TerminalPlacement,
    TerminalProjectHold,
};
use tauri::{AppHandle, Emitter, Manager};

use crate::error::AppError;
use crate::runtime::LocalRuntime;

pub(crate) fn delivery(app: &AppHandle) -> TerminalHost {
    let event_app = app.clone();
    let exit_app = app.clone();
    TerminalHost {
        discovery_path: crate::mcp::ipc::discovery_path_for_app(app).ok(),
        deliver: Arc::new(move |event| {
            let result = match event {
                TerminalEvent::Output(event) => event_app.emit("terminal:output", event),
                TerminalEvent::Error(event) => event_app.emit("terminal:error", event),
                TerminalEvent::Exit(event) => event_app.emit("terminal:exit", event),
            };
            if let Err(error) = result {
                tracing::debug!(%error, "terminal presentation is unavailable");
            }
        }),
        finished: Arc::new(move |pty_id, hold| {
            crate::git::delivery::service(&exit_app).observe_terminal_holding(pty_id, None, hold);
        }),
    }
}

impl TerminalPlacement for LocalRuntime<'_> {
    fn terminal_manager(&self) -> &TerminalManager {
        self.app.state::<TerminalManager>().inner()
    }

    fn terminal_host(&self) -> TerminalHost {
        delivery(self.app)
    }

    fn terminal_identity(&self) -> &svode_runtime::identity::RuntimeHost {
        self.host
    }
    fn terminal_client(&self) -> TerminalClient {
        let identity = self.host.identity();
        TerminalClient {
            connection: self.webview_label.to_owned(),
            device: identity.owner().device_id,
            name: identity.machine.name.clone(),
        }
    }

    fn terminal_stream(&self) -> Option<svode_runtime::stream::Stream> {
        self.stream.clone()
    }
    fn terminal_project_current(&self, project_id: &str) -> bool {
        if self.webview_label.starts_with("linked-session:") {
            return self
                .app
                .state::<crate::runtime::remote::RemoteRoutes>()
                .linked
                .local_consumer_current(self.app, self.webview_label, project_id);
        }
        self.app
            .state::<crate::app_windows::AppWindowState>()
            .bound_project_id(self.window_label)
            .as_deref()
            == Some(project_id)
    }

    fn terminal_attachment_current(&self, project_id: &str) -> bool {
        (self.webview_label.starts_with("linked-session:") || self.has_active_signal_connection())
            && self.terminal_project_current(project_id)
    }

    async fn terminal_hold(
        &self,
        project: &str,
    ) -> Result<(Option<TerminalProjectHold>, Option<WorkLease>), AppError> {
        let claim = crate::project_runtime::claim_project(self.app, Path::new(project)).await?;
        Ok((
            crate::project_runtime::turn_hold(Some(claim)).map(TerminalProjectHold::Embedded),
            None,
        ))
    }

    fn allows_device_paths(&self) -> bool {
        true
    }
}
