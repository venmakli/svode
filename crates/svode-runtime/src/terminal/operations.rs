//! Generic terminal operations use the same registry in both placements.

use super::{PanelSubscription, PanelTerminal, TerminalClient, TerminalProject};
use crate::{Address, error::AppError, registry::operations};
use uuid::Uuid;

operations! {
    capability Terminals;
    trait TerminalOperations {
        Spawn => terminal_spawn(project_path: String, space_path: String, cols: u16, rows: u16)
            -> PanelTerminal, AppError; Space, Create;
            |p| Address::Space { space: &p.space_path, project: Some(&p.project_path) };
            @channel ["projectPath" => project_path, "spacePath" => space_path];
        SpawnSession => terminal_spawn_session(project_path: String, space_path: String, title: String, attempt_id: Uuid, cols: u16, rows: u16)
            -> PanelTerminal, AppError; Space, Create;
            |p| Address::Space { space: &p.space_path, project: Some(&p.project_path) };
            @channel ["projectPath" => project_path, "spacePath" => space_path];
        List => terminal_list(project_path: String)
            -> Vec<PanelTerminal>, AppError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Subscribe => terminal_subscribe(project_path: String, pty_id: String, after: u64)
            -> Uuid, AppError; Project, Subscription;
            |p| Address::Project(&p.project_path);
            @stream positioned;
        Unsubscribe => terminal_unsubscribe(project_path: String, subscription: Uuid)
            -> (), AppError; Project, Subscription;
            |p| Address::Project(&p.project_path);
            @stream positioned;
        Takeover => terminal_takeover(project_path: String, pty_id: String, attachment: Uuid)
            -> (), AppError; Project, Change;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Write => terminal_write(project_path: String, pty_id: String, grant: Uuid, data: String)
            -> (), AppError; Project, Change;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Resize => terminal_resize(project_path: String, pty_id: String, grant: Uuid, cols: u16, rows: u16)
            -> (), AppError; Project, Change;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Kill => terminal_kill(project_path: String, pty_id: String)
            -> (), AppError; Project, Change;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Paths => terminal_prepare_paths(project_path: String, pty_id: String, paths: Vec<String>)
            -> String, AppError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Resource => terminal_prepare_resource_paths(project_path: String, space_path: String,
            pty_id: String, version: u8, resource_kind: String, relative_path: String)
            -> String, AppError; Space, Read;
            |p| Address::Space { space: &p.space_path, project: Some(&p.project_path) };
            @channel ["projectPath" => project_path, "spacePath" => space_path];
    }
}

use super::{TerminalHost, TerminalManager, TerminalProjectHold, TerminalResourcePath};
use crate::lifecycle::WorkLease;

/// Placement supplies only admission/retention and delivery of local events.
/// Commands, path checks, process ownership and output live in the runtime.
pub trait TerminalPlacement: Sync {
    fn terminal_manager(&self) -> &TerminalManager;
    fn terminal_host(&self) -> TerminalHost;
    fn terminal_identity(&self) -> &crate::identity::RuntimeHost;
    fn terminal_client(&self) -> TerminalClient;
    fn terminal_stream(&self) -> Option<crate::stream::Stream> {
        None
    }
    /// The byte-channel provider already resolves the issued project. The
    /// embedded adapter additionally fences the current window binding.
    fn terminal_project_current(&self, _project_id: &str) -> bool {
        true
    }
    /// A positioned attachment also depends on the renderer connection.
    fn terminal_attachment_current(&self, project_id: &str) -> bool {
        self.terminal_project_current(project_id)
    }

    fn terminal_hold(
        &self,
        project: &str,
    ) -> impl std::future::Future<
        Output = Result<(Option<TerminalProjectHold>, Option<WorkLease>), AppError>,
    > + Send;
    fn allows_device_paths(&self) -> bool;
}

pub(crate) async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| AppError::General(format!("Terminal task failed: {error}")))?
}

pub(crate) async fn project(
    host: &impl TerminalPlacement,
    path: &str,
) -> Result<TerminalProject, AppError> {
    let identity = host.terminal_identity();
    let config = identity.config_dir().to_owned();
    let machine = identity.identity().machine.id;
    let instance = identity.identity().instance_id;
    let path = path.to_owned();
    blocking(move || TerminalProject::resolve(&config, machine, instance, &path)).await
}

impl<T: TerminalPlacement> TerminalOperations for T {
    async fn terminal_spawn(
        &self,
        project_path: String,
        space_path: String,
        cols: u16,
        rows: u16,
    ) -> Result<PanelTerminal, AppError> {
        let origin = project(self, &project_path).await?;
        let (claim, work) = self.terminal_hold(&project_path).await?;
        let manager = self.terminal_manager().clone();
        let host = self.terminal_host();
        blocking(move || manager.spawn_panel(host, origin, space_path, cols, rows, claim, work))
            .await
    }

    async fn terminal_spawn_session(
        &self,
        project_path: String,
        space_path: String,
        title: String,
        attempt_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> Result<PanelTerminal, AppError> {
        let origin = project(self, &project_path).await?;
        let _admission = self.terminal_manager().lock_reentry().await;
        if !self.terminal_project_current(origin.project_id()) {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        if let Some(existing) =
            self.terminal_manager()
                .pending_attempt(&origin, &space_path, &title, attempt_id)?
        {
            return Ok(existing);
        }
        let (claim, work) = self.terminal_hold(&project_path).await?;
        if !self.terminal_project_current(origin.project_id()) {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        let manager = self.terminal_manager().clone();
        let host = self.terminal_host();
        blocking(move || {
            manager.spawn_pending_session(
                host, origin, space_path, title, attempt_id, cols, rows, claim, work,
            )
        })
        .await
    }

    async fn terminal_list(&self, project_path: String) -> Result<Vec<PanelTerminal>, AppError> {
        let origin = project(self, &project_path).await?;
        let manager = self.terminal_manager().clone();
        blocking(move || manager.panel_list(&origin)).await
    }

    async fn terminal_subscribe(
        &self,
        project_path: String,
        pty_id: String,
        after: u64,
    ) -> Result<Uuid, AppError> {
        let stream = self
            .terminal_stream()
            .ok_or(AppError::RuntimeCapabilityUnavailable)?;
        let mut subscription = open_terminal_subscription(
            self,
            &project_path,
            &pty_id,
            self.terminal_client(),
            after,
            true,
        )
        .await?;
        let id = subscription.id();
        if let Some(first) = subscription.next().await {
            if !stream.send(first) {
                return Err(AppError::General("Terminal attachment unavailable".into()));
            }
        }
        tokio::spawn(async move {
            while let Some(item) = subscription.next().await {
                if !stream.send(item) {
                    break;
                }
            }
        });
        Ok(id)
    }

    async fn terminal_unsubscribe(
        &self,
        project_path: String,
        subscription: Uuid,
    ) -> Result<(), AppError> {
        let origin = project(self, &project_path).await?;
        self.terminal_manager().detach_panel(
            &origin,
            &self.terminal_client().connection,
            subscription,
        );
        Ok(())
    }

    async fn terminal_takeover(
        &self,
        project_path: String,
        pty_id: String,
        attachment: Uuid,
    ) -> Result<(), AppError> {
        let origin = project(self, &project_path).await?;
        self.terminal_manager().takeover_panel(
            &origin,
            &pty_id,
            &self.terminal_client().connection,
            attachment,
        )
    }

    async fn terminal_write(
        &self,
        project_path: String,
        pty_id: String,
        grant: Uuid,
        data: String,
    ) -> Result<(), AppError> {
        let origin = project(self, &project_path).await?;
        self.terminal_manager()
            .panel_write(
                &origin,
                &pty_id,
                &self.terminal_client().connection,
                grant,
                data,
            )?
            .await
    }

    async fn terminal_resize(
        &self,
        project_path: String,
        pty_id: String,
        grant: Uuid,
        cols: u16,
        rows: u16,
    ) -> Result<(), AppError> {
        let origin = project(self, &project_path).await?;
        let manager = self.terminal_manager().clone();
        let client = self.terminal_client();
        blocking(move || {
            manager.panel_resize(&origin, &pty_id, &client.connection, grant, cols, rows)
        })
        .await
    }

    async fn terminal_kill(&self, project_path: String, pty_id: String) -> Result<(), AppError> {
        let origin = project(self, &project_path).await?;
        let manager = self.terminal_manager().clone();
        blocking(move || {
            manager.require_panel(&origin, &pty_id)?;
            manager.kill(&pty_id)
        })
        .await
    }

    async fn terminal_prepare_paths(
        &self,
        project_path: String,
        pty_id: String,
        paths: Vec<String>,
    ) -> Result<String, AppError> {
        // A file on the device cannot be resolved against a remote host.
        if !self.allows_device_paths() {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        let origin = project(self, &project_path).await?;
        let manager = self.terminal_manager().clone();
        blocking(move || {
            manager.require_panel(&origin, &pty_id)?;
            manager.prepare_paths(&pty_id, paths)
        })
        .await
    }

    async fn terminal_prepare_resource_paths(
        &self,
        project_path: String,
        space_path: String,
        pty_id: String,
        version: u8,
        resource_kind: String,
        relative_path: String,
    ) -> Result<String, AppError> {
        let origin = project(self, &project_path).await?;
        let manager = self.terminal_manager().clone();
        blocking(move || {
            manager.prepare_panel_resource(
                &origin,
                &pty_id,
                TerminalResourcePath {
                    version,
                    kind: resource_kind,
                    project_path,
                    space_path,
                    relative_path,
                },
            )
        })
        .await
    }
}

/// Open the same attachment from native IPC or an admitted R2 project address.
pub async fn open_terminal_subscription(
    host: &impl TerminalPlacement,
    project_path: &str,
    pty_id: &str,
    client: TerminalClient,
    after: u64,
    local: bool,
) -> Result<PanelSubscription, AppError> {
    let origin = project(host, project_path).await?;
    if !host.terminal_attachment_current(&origin.address.project_id) {
        return Err(AppError::RuntimeCapabilityUnavailable);
    }
    let subscription = host
        .terminal_manager()
        .attach_panel(&origin, pty_id, client, after, local)?;
    // A local project switch or renderer release may have raced resolution
    // and insertion. The window's detach and this second fence close both
    // sides of that race.
    if !host.terminal_attachment_current(&origin.address.project_id) {
        return Err(AppError::RuntimeCapabilityUnavailable);
    }
    Ok(subscription)
}
