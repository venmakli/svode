//! Desktop owns the client login attempt, its prompt and process tree. The
//! host installation policy and pre-consent observation format are owned by
//! svode-install. A retained interactive attempt owns the connection until dismissed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{
    bridge::{self, BridgeIo, ConnectError},
    catalog::{MachineCatalog, PendingProvision},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use svode_client::management::Owner;
use svode_client::outcomes::{self, Check};
use svode_core::process::{ProcessTree, TreeStop};
use svode_core::runtime::identity::{DeviceIdentity, MachineIdentity, ParticipantProfile};
use svode_install::host_inspection::HostInspection;
use svode_install::portable_inspection::{MAX_OUTPUT, SCRIPT, parse, supported_target};
use svode_protocol::{
    Capability, OperationKey, OperationOutcome, ProjectAddress, Rejection, RequestAddress,
    routing::names::{LIST_OPERATION, SELECT_OPERATION, SNAPSHOT_OPERATION},
    stream::PositionedItem,
};
use svode_runtime::{
    channel::{ChannelClient, ChannelError},
    project_open::{KnownProject, ProjectSelection},
};
use tauri::{AppHandle, Manager, Webview, ipc::Channel};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use super::installation::{self, Action, InstallOffer, UpdateWork};
use ulid::Ulid;

use super::{askpass, client};
use crate::runtime::remote::{RemoteProject, RemoteRoutes};

#[derive(Debug, Serialize)]
pub(crate) struct SshError {
    pub(super) code: &'static str,
    pub(crate) message: String,
}

impl SshError {
    pub(super) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(super) fn catalog(error: impl std::fmt::Display) -> Self {
        Self::new("SSH_CATALOG_FAILED", error.to_string())
    }
    pub(super) fn channel(error: ChannelError) -> Self {
        match error {
            ChannelError::Rejected(Rejection::MachineChanged { .. }) => Self::new(
                "SSH_MACHINE_CHANGED",
                "A different machine answers this saved address. Add it explicitly to keep the old project bindings.",
            ),
            ChannelError::Rejected(Rejection::IncompatibleGenerations { client, runtime })
                if client.max < runtime.min =>
            {
                Self::new(
                    "SSH_CLIENT_TOO_OLD",
                    "Update Svode Desktop on this computer.",
                )
            }
            error => Self::new("SSH_RUNTIME_FAILED", error.to_string()),
        }
    }
    pub(super) fn io(error: std::io::Error) -> Self {
        Self::new("SSH_FAILED", error.to_string())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ProvisionRequest {
    Create {
        name: String,
        icon: String,
        description: Option<String>,
        path: String,
    },
    Clone {
        url: String,
        #[serde(rename = "targetPath")]
        target_path: String,
    },
}

impl ProvisionRequest {
    fn operation(&self) -> &'static str {
        match self {
            Self::Create { .. } => "create_project",
            Self::Clone { .. } => "project_clone",
        }
    }
    fn path(&self) -> &str {
        match self {
            Self::Create { path, .. } => path,
            Self::Clone { target_path, .. } => target_path,
        }
    }
    fn parameters(self, progress: Option<String>) -> Map<String, Value> {
        let value = match self {
            Self::Create {
                name,
                icon,
                description,
                path,
            } => serde_json::json!({"name":name,"icon":icon,"description":description,"path":path}),
            Self::Clone { url, target_path } => {
                serde_json::json!({"url":url,"targetPath":target_path,"progressId":progress})
            }
        };
        value.as_object().expect("object parameters").clone()
    }
}

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum InspectionEvent {
    Connecting {
        address: String,
    },
    Prompt {
        id: String,
        #[serde(rename = "promptKind")]
        prompt_kind: askpass::PromptKind,
        text: String,
    },
    Inspected {
        report: Box<HostInspection>,
        supported: bool,
        #[serde(rename = "viewId")]
        view_id: String,
        #[serde(rename = "clientVersion")]
        client_version: String,
        #[serde(rename = "clientTooOld")]
        client_too_old: bool,
        #[serde(rename = "pendingUpdate")]
        pending_update: bool,
        #[serde(rename = "canConnect")]
        can_connect: bool,
        offer: Option<InstallOffer>,
        notice: Option<String>,
        #[serde(rename = "changeAttempted")]
        change_attempted: bool,
        update: Option<UpdateWork>,
    },
    Profile {
        #[serde(rename = "viewId")]
        view_id: String,
        machine: MachineIdentity,
        proposed: ParticipantProfile,
        notice: Option<String>,
    },
    Projects {
        #[serde(rename = "viewId")]
        view_id: String,
        machine: MachineIdentity,
        projects: Vec<KnownProject>,
        notice: Option<String>,
        #[serde(rename = "canProvision")]
        can_provision: bool,
        pending: Vec<PendingProvision>,
        #[serde(rename = "unknownKey")]
        unknown_key: Option<OperationKey>,
    },
    ProvisionAuth {
        #[serde(rename = "viewId")]
        view_id: String,
        machine: MachineIdentity,
        request: ProvisionRequest,
        plan: Value,
        notice: Option<String>,
    },
    ProvisionAuthConnectionLost {
        machine: MachineIdentity,
        request: ProvisionRequest,
        #[serde(rename = "planId")]
        plan_id: String,
    },
    ProvisionAuthUnconfirmed {
        #[serde(rename = "viewId")]
        view_id: String,
        machine: MachineIdentity,
        request: ProvisionRequest,
        #[serde(rename = "planId")]
        plan_id: String,
    },
    ProvisionProgress {
        phase: String,
        percent: u32,
    },
    ProvisionConnectionLost {
        machine: MachineIdentity,
    },
    ProjectReady {
        key: String,
    },
    ManageMachine {
        #[serde(rename = "viewId")]
        view_id: String,
        report: Box<super::machines::MachineReport>,
        intent: super::machines::MachineIntent,
        #[serde(rename = "inventoryChanged")]
        inventory_changed: bool,
    },
    MachineControlFinished {
        result: super::machines::MachineControlResult,
    },
    Recovered,
    Failed {
        code: &'static str,
        message: String,
    },
}

struct Active {
    id: String,
    cancel: watch::Sender<bool>,
    stop: Option<TreeStop>,
    master_stop: Option<TreeStop>,
    view: Option<String>,
    request: mpsc::Sender<Action>,
    prompt: Option<(String, askpass::PromptKind, oneshot::Sender<String>)>,
}

impl Active {
    fn cancel(self) {
        if let Some(stop) = self.stop {
            stop.kill();
        }
        if let Some(stop) = self.master_stop {
            stop.kill();
        }
        let _ = self.cancel.send(true);
    }
}

#[derive(Default)]
pub(crate) struct Attempts(Mutex<HashMap<String, Active>>);

fn stale() -> SshError {
    SshError::new(
        "SSH_ATTEMPT_ENDED",
        "This login attempt is no longer waiting for input",
    )
}

impl Attempts {
    fn begin(&self, owner: &str, id: &str) -> (watch::Receiver<bool>, mpsc::Receiver<Action>) {
        let (cancel, receiver) = watch::channel(false);
        let (request, actions) = mpsc::channel(1);
        if let Some(previous) = self.0.lock().unwrap().insert(
            owner.to_owned(),
            Active {
                id: id.to_owned(),
                cancel,
                stop: None,
                master_stop: None,
                view: None,
                request,
                prompt: None,
            },
        ) {
            previous.cancel();
        }
        (receiver, actions)
    }

    #[cfg(unix)]
    fn set_master(&self, owner: &str, id: &str, stop: TreeStop) -> Result<(), SshError> {
        let mut attempts = self.0.lock().unwrap();
        let attempt = attempts
            .get_mut(owner)
            .filter(|attempt| attempt.id == id)
            .ok_or_else(stale)?;
        attempt.master_stop = Some(stop);
        Ok(())
    }

    fn publish_view(&self, owner: &str, id: &str, view: &str) -> Result<(), SshError> {
        let mut attempts = self.0.lock().unwrap();
        let attempt = attempts
            .get_mut(owner)
            .filter(|attempt| attempt.id == id)
            .ok_or_else(stale)?;
        attempt.view = Some(view.to_owned());
        attempt.prompt = None;
        Ok(())
    }

    fn clear_prompt(&self, owner: &str, id: &str) {
        let mut attempts = self.0.lock().unwrap();
        if let Some(attempt) = attempts.get_mut(owner).filter(|attempt| attempt.id == id) {
            attempt.prompt = None;
        }
    }

    fn request(&self, owner: &str, id: &str, view: &str, action: Action) -> Result<(), SshError> {
        let mut attempts = self.0.lock().unwrap();
        let attempt = attempts
            .get_mut(owner)
            .filter(|attempt| attempt.id == id)
            .ok_or_else(stale)?;
        if attempt.view.as_deref() != Some(view) {
            return Err(stale());
        }
        attempt.request.try_send(action).map_err(|_| stale())?;
        attempt.view = None;
        Ok(())
    }

    fn set_stop(&self, owner: &str, id: &str, stop: TreeStop) -> Result<(), SshError> {
        let mut attempts = self.0.lock().unwrap();
        let attempt = attempts
            .get_mut(owner)
            .filter(|attempt| attempt.id == id)
            .ok_or_else(stale)?;
        attempt.stop = Some(stop);
        Ok(())
    }

    fn prompt(
        &self,
        owner: &str,
        id: &str,
        kind: askpass::PromptKind,
    ) -> Result<(String, oneshot::Receiver<String>), SshError> {
        let mut attempts = self.0.lock().unwrap();
        let attempt = attempts
            .get_mut(owner)
            .filter(|attempt| attempt.id == id)
            .ok_or_else(stale)?;
        if attempt.prompt.is_some() {
            return Err(stale());
        }
        let prompt_id = Ulid::new().to_string();
        let (sender, receiver) = oneshot::channel();
        attempt.prompt = Some((prompt_id.clone(), kind, sender));
        Ok((prompt_id, receiver))
    }

    fn answer(
        &self,
        owner: &str,
        id: &str,
        prompt: &str,
        mut answer: String,
    ) -> Result<(), SshError> {
        let mut attempts = self.0.lock().unwrap();
        let active = attempts
            .get_mut(owner)
            .filter(|attempt| attempt.id == id)
            .ok_or_else(stale)?;
        let (_, kind, _) = active
            .prompt
            .as_ref()
            .filter(|(pending, _, _)| pending == prompt)
            .ok_or_else(stale)?;
        if answer.len() >= askpass::MAX_REPLY
            || answer.contains(['\0', '\n', '\r'])
            || (*kind == askpass::PromptKind::Confirm && answer != "yes")
            || (*kind == askpass::PromptKind::Notice && !answer.is_empty())
        {
            return Err(SshError::new(
                "SSH_INVALID_REPLY",
                "The response is not valid for this request",
            ));
        }
        let (_, _, sender) = active.prompt.take().ok_or_else(stale)?;
        answer.push('\n');
        sender.send(answer).map_err(|_| stale())
    }

    fn transfer(&self, owner: &str, id: &str) -> Result<(), SshError> {
        let mut attempts = self.0.lock().unwrap();
        let attempt = attempts
            .get_mut(owner)
            .filter(|attempt| attempt.id == id)
            .ok_or_else(stale)?;
        attempt.stop = None;
        attempt.master_stop = None;
        attempt.prompt = None;
        Ok(())
    }

    fn finish(&self, owner: &str, id: &str) -> Option<Active> {
        let mut attempts = self.0.lock().unwrap();
        if attempts.get(owner).is_some_and(|attempt| attempt.id == id) {
            attempts.remove(owner)
        } else {
            None
        }
    }

    pub(crate) fn release_webview(&self, owner: &str) {
        if let Some(attempt) = self.0.lock().unwrap().remove(owner) {
            attempt.cancel();
        }
    }

    pub(crate) fn cancel_all(&self) {
        for (_, attempt) in self.0.lock().unwrap().drain() {
            attempt.cancel();
        }
    }
}

#[tauri::command]
pub(crate) fn ssh_inspect_start(
    webview: Webview,
    attempt_id: String,
    address: String,
    saved_copy: Option<String>,
    saved_machine: Option<Uuid>,
    recovery_copy_session: Option<u64>,
    registry_only: Option<bool>,
    link_origin: Option<ProjectAddress>,
    change_address: Option<bool>,
    machine_intent: Option<super::machines::MachineIntent>,
    events: Channel<InspectionEvent>,
) -> Result<(), SshError> {
    let registry_only = registry_only.unwrap_or(false);
    let change_address = change_address.unwrap_or(false);
    if (link_origin.is_some()
        && (saved_machine.is_none()
            || saved_copy.is_some()
            || change_address
            || registry_only
            || recovery_copy_session.is_some()
            || machine_intent.is_some()))
        || (machine_intent.is_some()
            && (saved_machine.is_none()
                || saved_copy.is_some()
                || change_address
                || registry_only
                || recovery_copy_session.is_some()))
        || (change_address
            && (saved_machine.is_none()
                || saved_copy.is_some()
                || registry_only
                || recovery_copy_session.is_some()
                || !client::valid_address(&address)))
        || (registry_only && (saved_copy.is_none() || recovery_copy_session.is_some()))
        || (saved_copy.is_none() && saved_machine.is_none() && !client::valid_address(&address))
        || attempt_id.len() > 128
        || attempt_id.is_empty()
    {
        return Err(SshError::new(
            "SSH_INVALID_ADDRESS",
            "Enter an SSH alias or user@host, without options or a path",
        ));
    }
    let app = webview.app_handle().clone();
    let owner = webview.label().to_owned();
    let recovery = recovery_copy_session
        .map(|session| {
            app.state::<RemoteRoutes>()
                .window(&owner)
                .filter(|route| {
                    route.copy_session() == Some(session)
                        && saved_copy.as_deref() == Some(route.root_key().as_str())
                })
                .ok_or_else(stale)
        })
        .transpose()?;
    let (cancel, actions) = app.state::<Attempts>().begin(&owner, &attempt_id);
    tauri::async_runtime::spawn(async move {
        let result = async {
            let (address, expected, selection, previous_address) =
                if saved_copy.is_some() || saved_machine.is_some() {
                    let app = app.clone();
                    tokio::task::spawn_blocking(move || {
                        let catalog = app.state::<MachineCatalog>();
                        if let Some(key) = saved_copy {
                            let (saved, project) = catalog.saved_project(&key)?;
                            Ok::<_, SshError>((
                                saved.address.clone(),
                                Some(saved.machine.id),
                                Some(project),
                                Some(saved.address),
                            ))
                        } else {
                            let saved = catalog.saved_machine(saved_machine.ok_or_else(stale)?)?;
                            let target = if change_address {
                                address
                            } else {
                                saved.address.clone()
                            };
                            Ok((target, Some(saved.machine.id), None, Some(saved.address)))
                        }
                    })
                    .await
                    .map_err(SshError::catalog)??
                } else {
                    (address, None, None, None)
                };
            if !client::valid_address(&address) {
                return Err(SshError::new(
                    "SSH_INVALID_ADDRESS",
                    "The stored SSH address is invalid. Add the machine explicitly.",
                ));
            }
            events
                .send(InspectionEvent::Connecting {
                    address: address.clone(),
                })
                .map_err(|_| stale())?;
            run_attempt(
                &app,
                &owner,
                &attempt_id,
                &address,
                &events,
                cancel,
                actions,
                expected,
                selection,
                recovery,
                registry_only,
                link_origin,
                previous_address,
                change_address,
                machine_intent,
            )
            .await
        }
        .await;
        if app
            .state::<Attempts>()
            .finish(&owner, &attempt_id)
            .is_some()
            && let Err(error) = result
        {
            let _ = events.send(InspectionEvent::Failed {
                code: error.code,
                message: error.message,
            });
        }
    });
    Ok(())
}

#[tauri::command]
pub(crate) fn ssh_inspect_action(
    webview: Webview,
    attempt_id: String,
    view_id: String,
    action: Action,
) -> Result<(), SshError> {
    webview
        .state::<Attempts>()
        .request(webview.label(), &attempt_id, &view_id, action)
}

#[tauri::command]
pub(crate) fn ssh_inspect_answer(
    webview: Webview,
    attempt_id: String,
    prompt_id: String,
    answer: String,
) -> Result<(), SshError> {
    webview
        .state::<Attempts>()
        .answer(webview.label(), &attempt_id, &prompt_id, answer)
}

#[tauri::command]
pub(crate) fn ssh_inspect_cancel(webview: Webview, attempt_id: String) {
    if let Some(attempt) = webview
        .state::<Attempts>()
        .finish(webview.label(), &attempt_id)
    {
        attempt.cancel();
    }
}

async fn bounded(reader: impl AsyncRead + Unpin, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "SSH inspection exceeded its output limit",
        ));
    }
    Ok(bytes)
}

async fn serve_prompts(
    listener: &TcpListener,
    token: &str,
    attempts: &Attempts,
    owner: &str,
    id: &str,
    events: &Channel<InspectionEvent>,
) -> SshError {
    match relay_prompts(listener, token, attempts, owner, id, events).await {
        Err(error) => error,
        Ok(()) => stale(),
    }
}

async fn relay_prompts(
    listener: &TcpListener,
    token: &str,
    attempts: &Attempts,
    owner: &str,
    id: &str,
    events: &Channel<InspectionEvent>,
) -> Result<(), SshError> {
    loop {
        let (mut socket, _) = listener.accept().await.map_err(SshError::io)?;
        // A connection which did not prove the attempt token cannot consume
        // or observe a prompt. It is simply closed.
        let Ok(Some(prompt)) = askpass::read_prompt(&mut socket, token).await else {
            continue;
        };
        let (prompt_id, answer) = attempts.prompt(owner, id, prompt.kind)?;
        events
            .send(InspectionEvent::Prompt {
                id: prompt_id,
                prompt_kind: prompt.kind,
                text: prompt.text,
            })
            .map_err(|_| stale())?;
        let response = answer.await.map_err(|_| stale())?;
        askpass::reply(&mut socket, response)
            .await
            .map_err(SshError::io)?;
    }
}

/// One interactive connection, with private authentication and process ownership.
/// On Unix its master stays open across inspection/consent/delivery. The
/// Windows E3 fallback uses independent explicit logins under the same policy.
struct Session<'a> {
    app: &'a AppHandle,
    owner: &'a str,
    id: &'a str,
    address: &'a str,
    events: &'a Channel<InspectionEvent>,
    client: Arc<client::Client>,
    listener: TcpListener,
    token: String,
    cancel: watch::Receiver<bool>,
    master: Option<Arc<Mutex<ProcessTree>>>,
}

impl Session<'_> {
    fn authenticate(&self, command: &mut tokio::process::Command) -> Result<(), SshError> {
        command
            .env(
                "SSH_ASKPASS",
                std::env::current_exe().map_err(SshError::io)?,
            )
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(
                askpass::ENDPOINT_ENV,
                self.listener
                    .local_addr()
                    .map_err(SshError::io)?
                    .to_string(),
            )
            .env(askpass::TOKEN_ENV, &self.token);
        if *self.cancel.borrow() {
            return Err(stale());
        }
        Ok(())
    }

    #[cfg(unix)]
    async fn open_master(&mut self) -> Result<(), SshError> {
        let mut command = self.client.master(self.address).map_err(SshError::io)?;
        self.authenticate(&mut command)?;
        let mut tree = ProcessTree::spawn_without_terminal(&mut command).map_err(SshError::io)?;
        let attempts = self.app.state::<Attempts>();
        attempts.set_master(self.owner, self.id, tree.stop())?;
        let ready = async {
            loop {
                if Arc::get_mut(&mut self.client)
                    .expect("master not shared yet")
                    .master_ready()
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        };
        tokio::select! {
            result = ready => result?,
            status = tree.wait() => {
                status.map_err(SshError::io)?;
                return Err(SshError::new("SSH_FAILED", self.client.master_diagnostic()));
            }
            error = serve_prompts(&self.listener, &self.token, &attempts, self.owner, self.id, self.events) => return Err(error),
            _ = self.cancel.changed() => return Err(stale()),
            _ = tokio::time::sleep(Duration::from_secs(300)) => return Err(SshError::new("SSH_TIMEOUT", "Timed out waiting for SSH authentication.")),
        }
        self.master = Some(Arc::new(Mutex::new(tree)));
        Ok(())
    }

    async fn run(
        &mut self,
        command: &str,
        input: &[u8],
        limit: usize,
    ) -> Result<CommandOutput, SshError> {
        let mut process = self.client.command(self.address);
        process.arg(command);
        self.authenticate(&mut process)?;
        let attempts = self.app.state::<Attempts>();
        let mut tree = ProcessTree::spawn_without_terminal(&mut process).map_err(SshError::io)?;
        attempts.set_stop(self.owner, self.id, tree.stop())?;
        let result = tokio::select! {
            result = collect_command(&mut tree, input, limit) => result,
            error = serve_prompts(&self.listener, &self.token, &attempts, self.owner, self.id, self.events) => Err(error),
            _ = self.cancel.changed() => Err(stale()),
            _ = tokio::time::sleep(Duration::from_secs(300)) => Err(SshError::new("SSH_TIMEOUT", "Timed out waiting for the SSH command. Check the host before retrying.")),
        };
        attempts.clear_prompt(self.owner, self.id);
        result
    }

    async fn connect_bridge(
        &mut self,
        device: DeviceIdentity,
        expected: Option<Uuid>,
        join_only: bool,
    ) -> Result<ChannelClient, ConnectError> {
        let mut command = self.client.command(self.address);
        command.arg(bridge::command(join_only));
        self.authenticate(&mut command).map_err(ConnectError::Ssh)?;
        let attempts = self.app.state::<Attempts>();
        let tree = ProcessTree::spawn_without_terminal(&mut command)
            .map_err(|error| ConnectError::Ssh(SshError::io(error)))?;
        attempts
            .set_stop(self.owner, self.id, tree.stop())
            .map_err(ConnectError::Ssh)?;
        let io = BridgeIo::new(tree, self.client.clone(), self.master.clone());
        let result = tokio::select! {
            result = io.connect(device, expected) => result,
            error = serve_prompts(&self.listener, &self.token, &attempts, self.owner, self.id, self.events) => Err(ConnectError::Ssh(error)),
            _ = self.cancel.changed() => Err(ConnectError::Ssh(stale())),
        };
        attempts.clear_prompt(self.owner, self.id);
        result
    }

    async fn inspect(&mut self) -> Result<HostInspection, SshError> {
        let output = self
            .run("/bin/sh -s", SCRIPT.as_bytes(), MAX_OUTPUT)
            .await?;
        parse(&output.success()?).map_err(|error| SshError::new(error.code, error.message))
    }
}

async fn machine_flow(
    session: &mut Session<'_>,
    machine: Uuid,
    intent: super::machines::MachineIntent,
    actions: &mut mpsc::Receiver<Action>,
) -> Result<(), SshError> {
    use super::machines::{self, MachineControlResult, MachineIntent, MachineReport, ModeOutcome};
    use crate::runtime::remote::status::{ConnectionFailure, ConnectionPhase};
    use svode_runtime::lifecycle::{RuntimeMode, StopOutcome};
    let device = machines::device(session.app).await?;
    loop {
        // No installation, startup, or repair in the management preflight.
        let status = session
            .run(
                &machines::service_command(machine, None, None)?,
                &[],
                MAX_OUTPUT,
            )
            .await?;
        let service = machines::read_service_report(status, machine);
        if service
            .as_ref()
            .is_err_and(|error| error.code == "SSH_MACHINE_CHANGED")
        {
            return Err(service.unwrap_err());
        }
        let mut report = service
            .map(MachineReport::from_service)
            .unwrap_or_else(|error| {
                let mut report = MachineReport::blank(ConnectionPhase::Connecting);
                report.diagnostic = Some(error.message);
                report
            });
        let mut channel = None;
        // The guarded report can prove a stopped runtime and its configured
        // OS guarantees without ever starting it. Otherwise negotiate with
        // the exact running instance through the existing join-only bridge.
        if report.phase != ConnectionPhase::RuntimeStopped {
            match session
                .connect_bridge(device.clone(), Some(machine), true)
                .await
            {
                Ok(client) => {
                    if let Err(error) = report.observe(&client).await {
                        report.diagnostic = Some(error.message);
                        report.lifecycle = None;
                    }
                    channel = Some(client);
                }
                Err(error) => {
                    let failure: ConnectionFailure = match error {
                        ConnectError::Channel(error) => {
                            crate::runtime::remote::status::channel_failure(error)
                        }
                        ConnectError::Ssh(error) => bridge::classify_join_failure(error.message),
                    };
                    report.connection_failure(failure);
                }
            }
        }
        let mut inventory_changed = false;
        loop {
            if *session.cancel.borrow() {
                return Ok(());
            }
            let view_id = Ulid::new().to_string();
            session
                .app
                .state::<Attempts>()
                .publish_view(session.owner, session.id, &view_id)?;
            session
                .events
                .send(InspectionEvent::ManageMachine {
                    view_id,
                    report: Box::new(report.clone()),
                    intent,
                    inventory_changed,
                })
                .map_err(|_| stale())?;
            let Some(action) = (tokio::select! {
                action = actions.recv() => action,
                _ = session.cancel.changed() => None,
            }) else {
                return Ok(());
            };
            if matches!(action, Action::Refresh) {
                break;
            }
            // The local binding must still be the one this prompt authenticated.
            if session
                .app
                .state::<MachineCatalog>()
                .saved_machine(machine)?
                .address
                != session.address
            {
                return Err(stale());
            }
            match action {
                Action::StopMachine { confirmation } if intent == MachineIntent::Stop => {
                    let current = report
                        .lifecycle
                        .as_ref()
                        .filter(|status| !status.stopping && status.confirmation == confirmation)
                        .ok_or_else(stale)?;
                    let client = channel
                        .as_ref()
                        .filter(|client| client.hello().instance_id == current.instance_id)
                        .ok_or_else(stale)?;
                    match machines::stop_runtime(client, Some(confirmation)).await? {
                        StopOutcome::NeedsConfirmation { status } => {
                            report.set_lifecycle(status);
                            inventory_changed = true;
                        }
                        StopOutcome::Stopping => {
                            session
                                .events
                                .send(InspectionEvent::MachineControlFinished {
                                    result: MachineControlResult::StopRequested,
                                })
                                .map_err(|_| stale())?;
                            return Ok(());
                        }
                    }
                }
                Action::SetMachineMode { mode, confirmation } if intent == MachineIntent::Mode => {
                    let can_change = matches!(report.installation.as_ref(), Some(svode_install::host_inspection::HostInstallation::Installed { active, .. }) if active.kind == svode_install::host_inspection::RuntimeKind::Standalone)
                        && (report.phase == ConnectionPhase::RuntimeStopped
                            || (report.phase == ConnectionPhase::Connected
                                && report.lifecycle.is_some()));
                    if !can_change
                        || report
                            .service_enabled
                            .is_none_or(|enabled| enabled == (mode == RuntimeMode::Permanent))
                            && !report.cleanup_pending
                    {
                        return Err(stale());
                    }
                    if confirmation.as_deref()
                        != report
                            .lifecycle
                            .as_ref()
                            .map(|status| status.confirmation.as_str())
                    {
                        return Err(stale());
                    }
                    let output = session
                        .run(
                            &machines::service_command(
                                machine,
                                Some(mode),
                                confirmation.as_deref(),
                            )?,
                            &[],
                            MAX_OUTPUT,
                        )
                        .await
                        .map_err(|error| SshError::new(
                            "SSH_OUTCOME_UNKNOWN",
                            format!("The mode change was not confirmed. Check machine status before trying again. {}", error.message)
                        ))?;
                    match machines::parse_mode_outcome(output, mode)? {
                        ModeOutcome::NeedsConfirmation(status) => {
                            // The service owner rejected this exact intent; the
                            // updated inventory must be explicitly confirmed.
                            report.set_lifecycle(status);
                            inventory_changed = true;
                        }
                        ModeOutcome::Changed => {
                            session
                                .events
                                .send(InspectionEvent::MachineControlFinished {
                                    result: MachineControlResult::ModeChanged,
                                })
                                .map_err(|_| stale())?;
                            return Ok(());
                        }
                    }
                }
                _ => return Err(stale()),
            }
        }
    }
}

async fn run_attempt(
    app: &AppHandle,
    owner: &str,
    id: &str,
    address: &str,
    events: &Channel<InspectionEvent>,
    cancel: watch::Receiver<bool>,
    mut actions: mpsc::Receiver<Action>,
    expected: Option<Uuid>,
    selection: Option<ProjectAddress>,
    recovery: Option<Arc<RemoteProject>>,
    registry_only: bool,
    link_origin: Option<ProjectAddress>,
    previous_address: Option<String>,
    change_address: bool,
    machine_intent: Option<super::machines::MachineIntent>,
) -> Result<(), SshError> {
    let client = client::Client::new().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SshError::new("SSH_NOT_FOUND", "OpenSSH is not installed on this computer")
        } else {
            SshError::io(error)
        }
    })?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(SshError::io)?;
    let mut session = Session {
        app,
        owner,
        id,
        address,
        events,
        client: Arc::new(client),
        listener,
        token: format!("{}{}", Ulid::new(), Ulid::new()),
        cancel,
        master: None,
    };
    #[cfg(unix)]
    session.open_master().await?;
    let mut report = session.inspect().await?;
    if let Some(intent) = machine_intent {
        return machine_flow(
            &mut session,
            expected.ok_or_else(stale)?,
            intent,
            &mut actions,
        )
        .await;
    }
    if change_address {
        let expected = expected.ok_or_else(stale)?;
        let previous = previous_address.ok_or_else(stale)?;
        // Unlike a normal explicit project opening this operation must not
        // start an unverified runtime or offer installation on a new address.
        // The guarded read-only service status also works for a stopped host.
        let command = super::machines::service_command(expected, None, None)?;
        let status = session.run(&command, &[], MAX_OUTPUT).await?;
        let machine = match super::machines::read_service_report(status, expected) {
            Ok(report) => report.machine,
            Err(error) if error.code == "SSH_MACHINE_CHANGED" => return Err(error),
            Err(_) => {
                // Compatible legacy installations may not have the guarded
                // status command. The join-only handshake still pins identity.
                let device = super::machines::device(app).await?;
                let channel = session
                    .connect_bridge(device, Some(expected), true)
                    .await
                    .map_err(|error| match error {
                        ConnectError::Ssh(error) => error,
                        ConnectError::Channel(error) => SshError::channel(error),
                    })?;
                channel.machine_identity()
            }
        };
        if *session.cancel.borrow() {
            return Ok(());
        }
        let handle = app.clone();
        let replacement = address.to_owned();
        tokio::task::spawn_blocking(move || {
            handle
                .state::<MachineCatalog>()
                .refresh_machine(machine, &previous, replacement)
        })
        .await
        .map_err(SshError::catalog)??;
        app.state::<crate::runtime::RuntimeSignals>().publish(
            &svode_runtime::signals::Signal::Project(
                svode_runtime::signals::ProjectSignal::RegistryChanged(()),
            ),
        );
        events
            .send(InspectionEvent::Recovered)
            .map_err(|_| stale())?;
        return Ok(());
    }
    let client_version = app.package_info().version.to_string();
    let mut notice = None;
    let mut change_attempted = false;
    let mut update = None;
    let mut negotiated_update = false;
    let mut auto_connect = expected.is_some();
    loop {
        let offer = if negotiated_update && installation::can_upgrade(&report, &client_version) {
            Some(InstallOffer::Update)
        } else {
            installation::offer(&report, &client_version)
        };
        let can_connect = supported_target(&report).is_some()
            && offer.is_none()
            && installation::has_bridge(&report)
            && !negotiated_update;
        if expected.is_some()
            && (offer.is_some() || (!can_connect && installation::pending_standalone(&report)))
        {
            return Err(SshError::new(
                "SSH_MACHINE_UNVERIFIED",
                "The saved machine cannot be verified before installation. Add the machine explicitly to approve changes.",
            ));
        }
        let action = if auto_connect && can_connect {
            auto_connect = false;
            Action::Connect
        } else {
            auto_connect = false;
            let view = Ulid::new().to_string();
            app.state::<Attempts>().publish_view(owner, id, &view)?;
            events
                .send(InspectionEvent::Inspected {
                    supported: supported_target(&report).is_some(),
                    report: Box::new(report.clone()),
                    view_id: view,
                    client_version: client_version.clone(),
                    client_too_old: svode_install::host_inspection::legacy_upgrade_would_downgrade(
                        &report,
                        &client_version,
                    ),
                    offer,
                    pending_update: expected.is_none() && installation::pending_standalone(&report),
                    can_connect,
                    notice: notice.take(),
                    change_attempted,
                    update: update.clone(),
                })
                .map_err(|_| stale())?;
            let Some(action) = (tokio::select! {
                action = actions.recv() => action,
                _ = session.cancel.changed() => None,
            }) else {
                return Ok(());
            };
            action
        };
        match action {
            Action::Connect => {
                if !can_connect {
                    return Err(stale());
                }
                let device = if expected.is_none() {
                    super::machines::device_for_connection(app).await?
                } else {
                    super::machines::device(app).await?
                };
                let before = report.clone();
                match session
                    .connect_bridge(device.clone(), expected, false)
                    .await
                {
                    Ok(channel) => {
                        let machine = channel.machine_identity();
                        let app = app.clone();
                        let addr = address.to_owned();
                        let persisted = machine.clone();
                        let previous = previous_address.clone();
                        tokio::task::spawn_blocking(move || {
                            let catalog = app.state::<MachineCatalog>();
                            if let Some(previous) = previous {
                                catalog.refresh_machine(persisted, &previous, addr)
                            } else {
                                catalog.save_machine(persisted, addr)
                            }
                        })
                        .await
                        .map_err(SshError::catalog)??;
                        // An authenticated, deliberate connect is the only
                        // action that clears the local disconnect gate.
                        if link_origin.is_none() {
                            session
                                .app
                                .state::<RemoteRoutes>()
                                .resume_machine(machine.id);
                        }
                        return project_flow(
                            &mut session,
                            channel,
                            machine,
                            device,
                            selection,
                            recovery,
                            registry_only,
                            link_origin,
                            &mut actions,
                        )
                        .await;
                    }
                    Err(ConnectError::Channel(error)) if installation::host_too_old(&error) => {
                        report = session.inspect().await?;
                        if report != before {
                            negotiated_update = false;
                            notice = Some("The installation changed while connecting. Check compatibility again.".to_owned());
                        } else if expected.is_none()
                            && (installation::can_upgrade(&report, &client_version)
                                || installation::pending_standalone(&report))
                        {
                            negotiated_update = true;
                            notice = Some("The host runtime protocol must be updated.".to_owned());
                        } else {
                            let reason = if installation::desktop_owned(&report) {
                                "Update Svode Desktop on the host machine."
                            } else if expected.is_some() {
                                "Update Svode on the host. Add the machine explicitly to approve an update because this saved installation's identity could not be verified."
                            } else {
                                "Update Svode on the host; the current installation cannot be replaced by this client."
                            };
                            return Err(SshError::new("SSH_HOST_TOO_OLD", reason));
                        }
                    }
                    Err(ConnectError::Channel(error)) => return Err(SshError::channel(error)),
                    Err(ConnectError::Ssh(error)) => return Err(error),
                }
            }
            Action::Refresh => {
                report = session.inspect().await?;
                negotiated_update = false;
                update = None;
            }
            Action::Install { archive } => {
                if offer.is_none() {
                    return Err(SshError::new(
                        "INSTALL_CONSENT_STALE",
                        "Inspect the host before approving the installation.",
                    ));
                }
                let target = supported_target(&report).ok_or_else(stale)?;
                let consent = svode_install::host_inspection::consent_digest(&report)
                    .map_err(|error| SshError::new(error.code, error.message))?;
                // Reuse the trusted build-resource verification; its recipient gets
                // exactly the verified bytes, independent of later path changes.
                let verified = installation::verified(app, archive, target).await;
                match verified {
                    Ok(verified) => {
                        change_attempted = true;
                        let result = session
                            .run(
                                &installation::install_command(&verified.sha256, &consent),
                                &verified.bytes,
                                MAX_OUTPUT,
                            )
                            .await
                            .and_then(CommandOutput::success);
                        // Never repeat a mutation after losing its result. The
                        // read-only probe is authoritative for the actual state.
                        report = session.inspect().await.map_err(|error| {
                            SshError::new("INSTALL_OUTCOME_UNKNOWN", format!(
                                "The installation result is unknown. Inspect the host before retrying. {}", error.message))
                        })?;
                        negotiated_update = false;
                        notice = result.err().map(|error| error.message);
                        update = None;
                        if installation::pending_standalone(&report) {
                            match read_work(&mut session, &mut report).await {
                                Ok(work) => update = work,
                                Err(error) => notice = Some(error.message),
                            }
                        }
                    }
                    Err(error) => notice = Some(error.message),
                }
            }
            Action::UpdateStatus => {
                if expected.is_some() || !installation::pending_standalone(&report) {
                    return Err(stale());
                }
                report = session.inspect().await?;
                negotiated_update = false;
                if installation::pending_standalone(&report) {
                    // This is an already approved candidate. Runtime status
                    // can complete recovery of that candidate, so report its
                    // current state rather than promising an untouched host.
                    change_attempted = true;
                    match read_work(&mut session, &mut report).await {
                        Ok(work) => update = work,
                        Err(error) => {
                            update = None;
                            notice = Some(error.message);
                        }
                    }
                } else {
                    update = None;
                    negotiated_update = false;
                }
            }
            Action::ConfirmUpdate { confirmation } => {
                if expected.is_some()
                    || !installation::pending_standalone(&report)
                    || update
                        .as_ref()
                        .is_none_or(|work: &UpdateWork| work.work.is_empty())
                    || update
                        .as_ref()
                        .and_then(|work: &UpdateWork| work.update_confirmation.as_deref())
                        != Some(confirmation.as_str())
                {
                    return Err(stale());
                }
                let command = installation::update_command(&confirmation).ok_or_else(stale)?;
                change_attempted = true;
                let result = session.run(&command, &[], MAX_OUTPUT).await;
                report = session.inspect().await.map_err(|error| {
                    SshError::new(
                        "INSTALL_OUTCOME_UNKNOWN",
                        format!(
                            "The update result is unknown. Inspect the host before retrying. {}",
                            error.message
                        ),
                    )
                })?;
                notice = match result {
                    Ok(output) if output.status.success() => None,
                    Ok(output) if output.status.code() == Some(2) => Some("The work or update changed. Review the current work before confirming again.".to_owned()),
                    Ok(output) => Some(output.success().unwrap_err().message),
                    Err(error) => Some(error.message),
                };
                update = None;
                negotiated_update = false;
                if installation::pending_standalone(&report) {
                    match read_work(&mut session, &mut report).await {
                        Ok(work) => update = work,
                        Err(error) => notice = Some(error.message),
                    }
                }
            }
            _ => return Err(stale()),
        }
    }
}

async fn owner_profile_proposal(app: &AppHandle) -> Option<ParticipantProfile> {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        // The proposal is optional. Offline/failed read remains a blank form,
        // never an implicit local server start.
        return app
            .state::<RemoteRoutes>()
            .local_git_profile_proposal()
            .await
            .ok()
            .flatten();
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = app;
        None
    }
}

async fn project_flow(
    session: &mut Session<'_>,
    channel: ChannelClient,
    machine: MachineIdentity,
    device: DeviceIdentity,
    saved: Option<ProjectAddress>,
    recovery: Option<Arc<RemoteProject>>,
    registry_only: bool,
    link_origin: Option<ProjectAddress>,
    actions: &mut mpsc::Receiver<Action>,
) -> Result<(), SshError> {
    let app = session.app;
    let attempts = app.state::<Attempts>();
    let mut notice = None;
    if channel.owner_profile_at_handshake().is_none() {
        if link_origin.is_some() {
            return Err(SshError::new(
                "SSH_PROFILE_REQUIRED",
                "Confirm the machine profile in Machines before linking a copy.",
            ));
        }
        let mut proposed = owner_profile_proposal(app)
            .await
            .unwrap_or(ParticipantProfile {
                name: String::new(),
                email: String::new(),
            });
        loop {
            let view = Ulid::new().to_string();
            attempts.publish_view(session.owner, session.id, &view)?;
            session
                .events
                .send(InspectionEvent::Profile {
                    view_id: view,
                    machine: machine.clone(),
                    proposed: proposed.clone(),
                    notice: notice.take(),
                })
                .map_err(|_| stale())?;
            let Some(Action::ConfirmProfile { profile }) = (tokio::select! {
                action = actions.recv() => action,
                _ = session.cancel.changed() => None,
            }) else {
                return Ok(());
            };
            proposed = profile.clone();
            match channel.confirm_owner_profile(&profile).await {
                Ok(_) => break,
                Err(ChannelError::Operation(error)) => notice = Some(operation_notice(error)),
                Err(error) => return Err(SshError::channel(error)),
            }
        }
    }

    if svode_client::management::admit_host(channel.hello(), SELECT_OPERATION).is_err() {
        return Err(SshError::new(
            "SSH_PROJECT_CAPABILITY",
            "The host runtime cannot open projects with this Desktop. Update the host runtime.",
        ));
    }

    if registry_only {
        let address = saved.ok_or_else(stale)?;
        Owner::from_host(channel.hello())
            .project(&address)
            .map_err(|_| stale())?;
        attempts.transfer(session.owner, session.id)?;
        let (key, prepared) = app.state::<RemoteRoutes>().prepare_authenticated_copy(
            address,
            channel,
            bridge::reconnect_connector(session.app.clone(), device, machine.id),
        );
        session
            .events
            .send(InspectionEvent::ProjectReady { key })
            .map_err(|_| stale())?;
        tokio::select! {
            _ = prepared.taken() => {},
            _ = session.cancel.changed() => {},
            _ = tokio::time::sleep(Duration::from_secs(300)) => {},
        }
        return Ok(());
    }

    let mut selected = saved
        .clone()
        .map(|address| ProjectSelection::Registered { address });
    let mut provision_key = None;
    let mut unknown_key = None;
    let can_provision = link_origin.is_none()
        && recovery.is_none()
        && channel
            .hello()
            .capabilities
            .contains(&Capability::ProjectProvisioning);
    loop {
        if *session.cancel.borrow() {
            return Ok(());
        }
        if let Some(selection) = selected.take() {
            if let Some(origin) = &link_origin {
                let ProjectSelection::Registered { address } = selection else {
                    return Err(SshError::new(
                        "SSH_LINK_REGISTERED",
                        "Choose an existing registered project.",
                    ));
                };
                if Owner::from_host(channel.hello()).project(&address).is_err()
                    || *session.cancel.borrow()
                {
                    return Err(stale());
                }
                // Host selection has opening/repair side effects. This read is
                // deliberately separate and does not transfer an active channel.
                let value = channel
                    .call(
                        RequestAddress::Host,
                        SNAPSHOT_OPERATION,
                        serde_json::json!({"address":address})
                            .as_object()
                            .expect("object")
                            .clone(),
                    )
                    .await
                    .map_err(SshError::channel)?;
                let snapshot: svode_runtime::projects::SpaceInfo =
                    serde_json::from_value(value).map_err(SshError::catalog)?;
                Owner::from_host(channel.hello())
                    .snapshot(&address, &snapshot.id)
                    .map_err(|_| stale())?;
                if snapshot.status != svode_core::index::resolver::SpaceStatus::Ready
                    || *session.cancel.borrow()
                {
                    return Err(SshError::new(
                        "SSH_LINK_UNAVAILABLE",
                        "The selected project is not available on this machine.",
                    ));
                }
                let host = super::catalog::copies::CopyContext::read(app).await?;
                let key = crate::runtime::copy_address::project_key(&address);
                let handle = app.clone();
                let cancel = session.cancel.clone();
                let origin = origin.clone();
                tokio::task::spawn_blocking(move || {
                    handle.state::<MachineCatalog>().save_linked_project(
                        &host,
                        origin,
                        address,
                        snapshot,
                        || {
                            if *cancel.borrow() {
                                Err(stale())
                            } else {
                                Ok(())
                            }
                        },
                    )
                })
                .await
                .map_err(SshError::catalog)??;
                app.state::<crate::runtime::RuntimeSignals>().publish(
                    &svode_runtime::signals::Signal::Project(
                        svode_runtime::signals::ProjectSignal::RegistryChanged(()),
                    ),
                );
                session
                    .events
                    .send(InspectionEvent::ProjectReady { key })
                    .map_err(|_| stale())?;
                return Ok(());
            }
            match select_project(&channel, selection).await {
                Ok((address, snapshot)) => {
                    if address.machine_id != machine.id {
                        return Err(SshError::new(
                            "SSH_MACHINE_CHANGED",
                            "The host returned a project for another machine.",
                        ));
                    }
                    if let Some(route) = &recovery {
                        let routes = app.state::<RemoteRoutes>();
                        if saved.as_ref() != Some(&address)
                            || !routes.current(session.owner, route)
                            || *session.cancel.borrow()
                        {
                            return Err(stale());
                        }
                        // Do not reopen the project in Desktop. The current
                        // route and its subscriptions/drafts retain their identity.
                        attempts.transfer(session.owner, session.id)?;
                        tokio::select! {
                            biased;
                            _ = session.cancel.changed() => return Ok(()),
                            restored = route.restore_channel(channel) => {
                                restored.map_err(|error| SshError::new(
                                    "SSH_RECOVERY_FAILED", operation_notice(error)
                                ))?;
                            }
                        }
                        if !routes.current(session.owner, route) {
                            return Err(stale());
                        }
                        session
                            .events
                            .send(InspectionEvent::Recovered)
                            .map_err(|_| stale())?;
                        return Ok(());
                    }
                    let app = app.clone();
                    let address_to_save = address.clone();
                    tokio::task::spawn_blocking(move || {
                        app.state::<MachineCatalog>()
                            .save_project(address_to_save, snapshot)
                    })
                    .await
                    .map_err(SshError::catalog)??;
                    if let Some(key) = provision_key.take() {
                        session
                            .app
                            .state::<MachineCatalog>()
                            .finish_provision(machine.id, key)?;
                    }
                    session
                        .app
                        .state::<crate::runtime::RuntimeSignals>()
                        .publish(&svode_runtime::signals::Signal::Project(
                            svode_runtime::signals::ProjectSignal::RegistryChanged(()),
                        ));
                    // Cancel now only ends the dialog. Its bridge and master
                    // have been handed to this copy's one-shot connector.
                    attempts.transfer(session.owner, session.id)?;
                    let (key, prepared) = session
                        .app
                        .state::<crate::runtime::remote::RemoteRoutes>()
                        .prepare_authenticated_copy(
                            address,
                            channel,
                            bridge::reconnect_connector(session.app.clone(), device, machine.id),
                        );
                    session
                        .events
                        .send(InspectionEvent::ProjectReady { key })
                        .map_err(|_| stale())?;
                    // The connector consumes the channel only after the
                    // guarded frontend opening starts. Dismissing the
                    // dialog releases any channel not yet taken by a window.
                    tokio::select! {
                        _ = prepared.taken() => {},
                        _ = session.cancel.changed() => {},
                        _ = tokio::time::sleep(Duration::from_secs(300)) => {},
                    }
                    return Ok(());
                }
                Err(ChannelError::Operation(error)) if recovery.is_some() => {
                    return Err(SshError::new(
                        "SSH_RECOVERY_FAILED",
                        operation_notice(error),
                    ));
                }
                Err(ChannelError::Operation(error)) => {
                    provision_key = None;
                    notice = Some(operation_notice(error));
                }
                Err(error) => {
                    if provision_key.is_some() {
                        session
                            .events
                            .send(InspectionEvent::ProvisionConnectionLost {
                                machine: machine.clone(),
                            })
                            .map_err(|_| stale())?;
                        return Ok(());
                    }
                    return Err(SshError::new(
                        "SSH_SELECTION_UNKNOWN",
                        format!(
                            "Could not confirm project selection. Reconnect to check the host registry before retrying: {error}"
                        ),
                    ));
                }
            }
        }
        let value = channel
            .call(RequestAddress::Host, LIST_OPERATION, Map::new())
            .await
            .map_err(SshError::channel)?;
        let projects: Vec<KnownProject> =
            serde_json::from_value(value).map_err(SshError::catalog)?;
        Owner::from_host(channel.hello())
            .catalogue(projects.iter().map(|record| &record.address))
            .map_err(|_| stale())?;
        let view = Ulid::new().to_string();
        attempts.publish_view(session.owner, session.id, &view)?;
        session
            .events
            .send(InspectionEvent::Projects {
                view_id: view,
                machine: machine.clone(),
                projects,
                notice: notice.take(),
                can_provision,
                pending: if link_origin.is_some() {
                    Vec::new()
                } else {
                    app.state::<MachineCatalog>()
                        .pending_provisions(machine.id)?
                },
                unknown_key: unknown_key.take(),
            })
            .map_err(|_| stale())?;
        match tokio::select! {
            action = actions.recv() => action,
            _ = session.cancel.changed() => None,
        } {
            Some(Action::SelectProject { selection }) => selected = Some(selection),
            Some(Action::ListProjects) => continue,
            Some(Action::ProvisionProject { request }) if can_provision => loop {
                match provision_project(session, &channel, request.clone()).await {
                    Ok((address, key)) => {
                        provision_key = Some(key);
                        selected = Some(ProjectSelection::Registered { address });
                    }
                    Err(ProvisionError::AuthRequired) => {
                        match provision_credentials(
                            session, &channel, &attempts, actions, &machine, &request,
                        )
                        .await?
                        {
                            CredentialFollowup::Retry => continue,
                            CredentialFollowup::Dismissed => {}
                            CredentialFollowup::Disconnected => return Ok(()),
                        }
                    }
                    Err(ProvisionError::Refused(message)) => notice = Some(message),
                    Err(ProvisionError::Unconfirmed) => {
                        session
                            .events
                            .send(InspectionEvent::ProvisionConnectionLost {
                                machine: machine.clone(),
                            })
                            .map_err(|_| stale())?;
                        return Ok(());
                    }
                    Err(ProvisionError::Abandoned) => return Ok(()),
                }
                break;
            },
            Some(Action::CheckProvisionCredentials { request, plan_id }) if can_provision => {
                // An authenticated reconnect checks a non-secret receipt for
                // the exact original known-refused clone. It can never save
                // credentials again or replay an unknown clone outcome.
                match check_provision_credentials(
                    session, &channel, &attempts, actions, &machine, &request, &plan_id,
                )
                .await?
                {
                    CredentialFollowup::Retry => {
                        match provision_project(session, &channel, request).await {
                            Ok((address, key)) => {
                                provision_key = Some(key);
                                selected = Some(ProjectSelection::Registered { address });
                            }
                            Err(ProvisionError::AuthRequired) => notice = Some("Git authentication is still required. Review the original clone before trying again.".into()),
                            Err(ProvisionError::Refused(message)) => notice = Some(message),
                            Err(ProvisionError::Unconfirmed) => {
                                session.events.send(InspectionEvent::ProvisionConnectionLost { machine: machine.clone() }).map_err(|_| stale())?;
                                return Ok(());
                            }
                            Err(ProvisionError::Abandoned) => return Ok(()),
                        }
                    }
                    CredentialFollowup::Dismissed => {}
                    CredentialFollowup::Disconnected => return Ok(()),
                }
            }
            Some(Action::CheckProvision { key }) if can_provision => {
                let pending = app
                    .state::<MachineCatalog>()
                    .pending_provisions(machine.id)?
                    .into_iter()
                    .find(|p| p.key == key)
                    .ok_or_else(stale)?;
                match provision_outcome(&channel, &pending.operation, key).await {
                    Ok(OperationOutcome::Completed { value }) => {
                        match provision_address(&channel, value) {
                            Ok(address) => {
                                provision_key = Some(key);
                                selected = Some(ProjectSelection::Registered { address });
                            }
                            Err(_) => {
                                unknown_key = Some(key);
                                notice = Some("The project operation outcome is unknown. Check the host registry.".into());
                            }
                        }
                    }
                    Ok(OperationOutcome::Failed { error }) => {
                        app.state::<MachineCatalog>()
                            .finish_provision(machine.id, key)?;
                        notice = Some(operation_notice(error));
                    }
                    Ok(OperationOutcome::Running) => {
                        notice = Some("The project operation is still running on the host.".into())
                    }
                    Ok(OperationOutcome::Unknown) => {
                        unknown_key = Some(key);
                        notice = Some(
                            "The project operation outcome is unknown. Check the host registry."
                                .into(),
                        );
                    }
                    Err(_) => {
                        session
                            .events
                            .send(InspectionEvent::ProvisionConnectionLost {
                                machine: machine.clone(),
                            })
                            .map_err(|_| stale())?;
                        return Ok(());
                    }
                }
            }
            Some(Action::ForgetProvision { key }) if can_provision => {
                // This is only available after a read has returned Unknown.
                // It forgets client verification metadata, not host work.
                let pending = app
                    .state::<MachineCatalog>()
                    .pending_provisions(machine.id)?
                    .into_iter()
                    .find(|p| p.key == key)
                    .ok_or_else(stale)?;
                match provision_outcome(&channel, &pending.operation, key).await {
                    Ok(OperationOutcome::Unknown) => app
                        .state::<MachineCatalog>()
                        .finish_provision(machine.id, key)?,
                    _ => {
                        notice =
                            Some("The previous project operation must be checked again.".into())
                    }
                }
            }
            _ => return Ok(()),
        }
    }
}

enum ProvisionError {
    AuthRequired,
    Refused(String),
    Unconfirmed,
    Abandoned,
}

fn provision_address(
    channel: &ChannelClient,
    value: Value,
) -> Result<ProjectAddress, ChannelError> {
    let project: svode_runtime::projects::SpaceInfo =
        serde_json::from_value(value).map_err(|_| ChannelError::InvalidMessage)?;
    Ok(ProjectAddress {
        machine_id: channel.hello().machine.id,
        project_id: project.id,
    })
}

async fn provision_outcome(
    channel: &ChannelClient,
    operation: &str,
    key: OperationKey,
) -> Result<OperationOutcome, ChannelError> {
    if Check::explicit(operation).map_err(ChannelError::Operation)? != Check::Home {
        return Err(ChannelError::InvalidMessage);
    }
    if outcomes::admit_key(operation, key, channel.hello().instance_id).is_err() {
        return Ok(OperationOutcome::Unknown);
    }
    channel
        .operation_outcome(RequestAddress::Host, operation, key)
        .await
}

async fn provision_project(
    session: &mut Session<'_>,
    channel: &ChannelClient,
    request: ProvisionRequest,
) -> Result<(ProjectAddress, OperationKey), ProvisionError> {
    if let ProvisionRequest::Clone { url, .. } = &request {
        if !svode_runtime::project_provisioning::valid_clone_url(url) {
            return Err(ProvisionError::Refused(
                "Invalid credential-free repository URL".into(),
            ));
        }
    }
    let operation = request.operation();
    let path = request.path().to_owned();
    // Preflight is read-only and uses the selected host, never a client path.
    let exists = match channel
        .call(
            RequestAddress::Host,
            "project_target_exists",
            Map::from_iter([("path".into(), serde_json::json!(path))]),
        )
        .await
    {
        Ok(value) => value.as_bool().ok_or(ProvisionError::Unconfirmed)?,
        Err(ChannelError::Operation(error)) => {
            return Err(ProvisionError::Refused(operation_notice(error)));
        }
        Err(_) => return Err(ProvisionError::Unconfirmed),
    };
    if operation == "project_clone" && exists {
        return Err(ProvisionError::Refused(format!(
            "The destination already exists on the host: {path}"
        )));
    }
    let key = channel.operation_key();
    let progress_id = (operation == "project_clone").then(|| Uuid::new_v4().to_string());
    let mut follower = if let Some(id) = &progress_id {
        Some(
            channel
                .follow(
                    RequestAddress::Host,
                    Capability::ProjectProvisioning,
                    id.clone(),
                    None,
                )
                .await
                .map_err(|_| {
                    ProvisionError::Refused(
                        "The host could not open the clone progress stream.".into(),
                    )
                })?,
        )
    } else {
        None
    };
    let catalog = session.app.state::<MachineCatalog>();
    catalog
        .begin_provision(PendingProvision {
            machine_id: channel.hello().machine.id,
            key,
            operation: operation.to_owned(),
            path,
        })
        .map_err(|e| ProvisionError::Refused(e.message))?;
    // The key is retained before the mutation can leave this device. A
    // cancelled waiter does not cancel accepted host work or lose the key.
    let call = channel.call_keyed(
        RequestAddress::Host,
        operation,
        request.parameters(progress_id),
        key,
    );
    tokio::pin!(call);
    let reply = loop {
        if let Some(follower) = follower.as_mut() {
            tokio::select! {
                result = &mut call => break result,
                _ = session.cancel.changed() => return Err(ProvisionError::Abandoned),
                item = follower.next() => {
                    match item {
                        Ok(Some(PositionedItem::Snapshot { value, .. } | PositionedItem::Delta { value, .. })) => {
                            if let (Some(phase), Some(percent)) = (value["phase"].as_str(), value["percent"].as_u64()) {
                                session.events.send(InspectionEvent::ProvisionProgress { phase:phase.to_owned(), percent:percent.min(100) as u32 }).map_err(|_| ProvisionError::Abandoned)?;
                            }
                        }
                        Ok(Some(PositionedItem::Gap)) => {},
                        Ok(None) | Err(_) => { break tokio::select! { result = &mut call => result, _ = session.cancel.changed() => return Err(ProvisionError::Abandoned) }; }
                    }
                }
            }
        } else {
            break tokio::select! { result = &mut call => result, _ = session.cancel.changed() => return Err(ProvisionError::Abandoned) };
        }
    };
    match reply {
        Ok(value) => provision_address(channel, value)
            .map(|address| (address, key))
            .map_err(|_| ProvisionError::Unconfirmed),
        Err(ChannelError::Operation(error)) => {
            // Definite typed rejection/failure; an unknown instance/key is
            // instead retained for an explicit read-only check.
            if matches!(
                error,
                svode_protocol::RuntimeError::OperationOutcomeUnknown
                    | svode_protocol::RuntimeError::OperationInstanceChanged
                    | svode_protocol::RuntimeError::RuntimeUnavailable
            ) {
                return Err(ProvisionError::Unconfirmed);
            }
            catalog
                .finish_provision(channel.hello().machine.id, key)
                .map_err(|_| ProvisionError::Unconfirmed)?;
            if matches!(&error, svode_protocol::RuntimeError::Operation { code, .. } if code == "git_auth_required")
            {
                Err(ProvisionError::AuthRequired)
            } else {
                Err(ProvisionError::Refused(operation_notice(error)))
            }
        }
        Err(_) => Err(ProvisionError::Unconfirmed),
    }
}

enum CredentialFollowup {
    Retry,
    Dismissed,
    Disconnected,
}

fn credential_parameters(request: &ProvisionRequest) -> Option<Map<String, Value>> {
    let ProvisionRequest::Clone { url, target_path } = request else {
        return None;
    };
    if !svode_runtime::project_provisioning::valid_clone_url(url) {
        return None;
    }
    Some(Map::from_iter([
        ("targetPath".into(), Value::String(target_path.clone())),
        ("remoteUrl".into(), Value::String(url.clone())),
    ]))
}

async fn provision_credentials(
    session: &mut Session<'_>,
    channel: &ChannelClient,
    attempts: &Attempts,
    actions: &mut mpsc::Receiver<Action>,
    machine: &MachineIdentity,
    request: &ProvisionRequest,
) -> Result<CredentialFollowup, SshError> {
    let params = credential_parameters(request).ok_or_else(stale)?;
    let mut notice = None;
    loop {
        let plan = channel.call(RequestAddress::Host, "git_credential_plan_clone", params.clone()).await.unwrap_or_else(|_| {
            serde_json::json!({"machineName":machine.name,"remoteUrl":params["remoteUrl"],"authMethod":"unknown","planId":null,"storage":null})
        });
        if plan["authMethod"] == "unknown" {
            notice = Some("The host could not verify Git credential storage. Update or check the host before retrying.".into());
        }
        let view = Ulid::new().to_string();
        attempts.publish_view(session.owner, session.id, &view)?;
        session
            .events
            .send(InspectionEvent::ProvisionAuth {
                view_id: view,
                machine: machine.clone(),
                request: request.clone(),
                plan: plan.clone(),
                notice: notice.take(),
            })
            .map_err(|_| stale())?;
        match tokio::select! { action = actions.recv() => action, _ = session.cancel.changed() => None }
        {
            Some(Action::SaveProvisionCredentials { submission })
                if plan["authMethod"] == "https"
                    && plan["planId"].as_str() == Some(&submission.plan_id) =>
            {
                let id = submission.plan_id;
                let mut values = params.clone();
                values.extend([
                    ("planId".into(), Value::String(id.clone())),
                    ("username".into(), Value::String(submission.username)),
                    ("password".into(), Value::String(submission.password)),
                ]);
                match channel
                    .call(RequestAddress::Host, "git_credential_save_clone", values)
                    .await
                {
                    Ok(_) => return Ok(CredentialFollowup::Retry),
                    Err(ChannelError::Operation(error))
                        if !matches!(
                            error,
                            svode_protocol::RuntimeError::OperationOutcomeUnknown
                                | svode_protocol::RuntimeError::OperationInstanceChanged
                                | svode_protocol::RuntimeError::RuntimeUnavailable
                        ) =>
                    {
                        notice = Some("The host could not verify saved Git credentials. Review the storage plan before trying again.".into());
                    }
                    Err(_) => {
                        session
                            .events
                            .send(InspectionEvent::ProvisionAuthConnectionLost {
                                machine: machine.clone(),
                                request: request.clone(),
                                plan_id: id,
                            })
                            .map_err(|_| stale())?;
                        return Ok(CredentialFollowup::Disconnected);
                    }
                }
            }
            Some(Action::CancelProvisionCredentials) => return Ok(CredentialFollowup::Dismissed),
            _ => return Ok(CredentialFollowup::Disconnected),
        }
    }
}

async fn check_provision_credentials(
    session: &mut Session<'_>,
    channel: &ChannelClient,
    attempts: &Attempts,
    actions: &mut mpsc::Receiver<Action>,
    machine: &MachineIdentity,
    request: &ProvisionRequest,
    plan_id: &str,
) -> Result<CredentialFollowup, SshError> {
    let mut params = credential_parameters(request).ok_or_else(stale)?;
    params.insert("planId".into(), Value::String(plan_id.into()));
    loop {
        match channel
            .call(
                RequestAddress::Host,
                "git_credential_check_clone",
                params.clone(),
            )
            .await
        {
            Ok(value) if value == "saved" => return Ok(CredentialFollowup::Retry),
            Ok(value) if value == "failed" => return Ok(CredentialFollowup::Dismissed),
            Err(_) => {
                session
                    .events
                    .send(InspectionEvent::ProvisionAuthConnectionLost {
                        machine: machine.clone(),
                        request: request.clone(),
                        plan_id: plan_id.into(),
                    })
                    .map_err(|_| stale())?;
                return Ok(CredentialFollowup::Disconnected);
            }
            _ => {}
        }
        let view = Ulid::new().to_string();
        attempts.publish_view(session.owner, session.id, &view)?;
        session
            .events
            .send(InspectionEvent::ProvisionAuthUnconfirmed {
                view_id: view,
                machine: machine.clone(),
                request: request.clone(),
                plan_id: plan_id.into(),
            })
            .map_err(|_| stale())?;
        match tokio::select! { action=actions.recv()=>action, _=session.cancel.changed()=>None } {
            Some(Action::CheckProvisionCredentials {
                request: next,
                plan_id: id,
            }) if id == plan_id
                && credential_parameters(&next).is_some_and(|mut p| {
                    p.insert("planId".into(), Value::String(id.clone()));
                    p == params
                }) => {}
            Some(Action::CancelProvisionCredentials) => return Ok(CredentialFollowup::Dismissed),
            _ => return Ok(CredentialFollowup::Disconnected),
        }
    }
}

fn operation_notice(error: svode_protocol::RuntimeError) -> String {
    use svode_protocol::RuntimeError;
    match error {
        RuntimeError::Operation { code, evidence } => evidence
            .as_str()
            .or_else(|| evidence.get("message").and_then(Value::as_str))
            .map(str::to_owned)
            .unwrap_or(code),
        RuntimeError::InvalidParameters { message } => message,
        RuntimeError::AddressDenied => {
            "The project is no longer available on the host. Choose a project on this machine."
                .into()
        }
        error => format!("{error:?}"),
    }
}

async fn select_project(
    channel: &ChannelClient,
    selection: ProjectSelection,
) -> Result<(ProjectAddress, svode_runtime::projects::SpaceInfo), ChannelError> {
    // Keyed operation, sent once. A lost response does not retry a mutation.
    let owner = Owner::from_host(channel.hello());
    let requested = match &selection {
        ProjectSelection::Registered { address } => {
            owner.project(address).map_err(ChannelError::Operation)?;
            Some(address)
        }
        ProjectSelection::Path { .. } => None,
    };
    let Value::Object(params) =
        serde_json::to_value(&selection).map_err(|_| ChannelError::InvalidMessage)?
    else {
        return Err(ChannelError::InvalidMessage);
    };
    let key = channel.operation_key();
    let value = channel
        .call_keyed(RequestAddress::Host, SELECT_OPERATION, params, key)
        .await?;
    let address: ProjectAddress =
        serde_json::from_value(value).map_err(|_| ChannelError::InvalidMessage)?;
    owner
        .selection(requested, &address)
        .map_err(|_| ChannelError::InvalidMessage)?;
    let value = channel
        .call(
            RequestAddress::Space {
                project: address.clone(),
                space_id: None,
            },
            "get_space_config",
            Map::new(),
        )
        .await?;
    let config = serde_json::from_value(value).map_err(|_| ChannelError::InvalidMessage)?;
    let snapshot = crate::runtime::remote::copy::project_snapshot(
        &crate::runtime::copy_address::project_key(&address),
        &config,
    );
    Ok((address, snapshot))
}

async fn read_work(
    session: &mut Session<'_>,
    report: &mut HostInspection,
) -> Result<Option<UpdateWork>, SshError> {
    let output = session
        .run(&installation::status_command(), &[], MAX_OUTPUT)
        .await?;
    let work = installation::parse_work(&output.success()?)
        .map_err(|error| SshError::new(error.code, error.message))?;
    // A status query may recover an abandoned update; show the subsequent
    // read-only report rather than a stale installation snapshot.
    *report = session.inspect().await?;
    if !installation::pending_standalone(report) {
        return Ok(None);
    }
    if let Some(token) = &work.update_confirmation {
        let expected = match &report.installation {
            svode_install::host_inspection::HostInstallation::Installed {
                pending: Some(pending),
                ..
            } => &pending.id,
            _ => return Ok(None),
        };
        if token.split_once(':').map(|(id, _)| id) != Some(expected.as_str()) {
            return Err(SshError::new(
                "INSTALL_CONSENT_STALE",
                "The pending update changed. Check the work again.",
            ));
        }
    }
    Ok(Some(work))
}

pub(super) struct CommandOutput {
    pub(super) status: std::process::ExitStatus,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    write_result: std::io::Result<()>,
}

impl CommandOutput {
    pub(super) fn success(self) -> Result<Vec<u8>, SshError> {
        if !self.status.success() {
            let detail = String::from_utf8_lossy(&self.stderr).trim().to_owned();
            return Err(SshError::new(
                "SSH_FAILED",
                if detail.is_empty() {
                    "The SSH command ended before completing.".into()
                } else {
                    detail
                },
            ));
        }
        self.write_result.map_err(SshError::io)?;
        Ok(self.stdout)
    }
}

pub(super) async fn collect_command(
    tree: &mut ProcessTree,
    input: &[u8],
    limit: usize,
) -> Result<CommandOutput, SshError> {
    let mut stdin = tree.child().stdin.take().expect("SSH stdin");
    let stdout = tree.child().stdout.take().expect("SSH stdout");
    let stderr = tree.child().stderr.take().expect("SSH stderr");
    let write = async move {
        let result = stdin.write_all(input).await;
        drop(stdin);
        Ok(result)
    };
    let (status, write_result, stdout, stderr) = tokio::try_join!(
        tree.wait(),
        write,
        bounded(stdout, limit),
        bounded(stderr, 64 * 1024)
    )
    .map_err(SshError::io)?;
    Ok(CommandOutput {
        status,
        write_result,
        stdout,
        stderr,
    })
}

#[cfg(test)]
async fn collect_inspection(
    tree: &mut ProcessTree,
    script: &str,
) -> Result<HostInspection, SshError> {
    let output = collect_command(tree, script.as_bytes(), MAX_OUTPUT).await?;
    parse(&output.success()?).map_err(|error| SshError::new(error.code, error.message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn the_fixed_probe_receives_eof_and_leaves_the_fixture_home_empty() {
        use std::process::Stdio;
        let home = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .arg("-s")
            .env("HOME", home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = ProcessTree::spawn_without_terminal(&mut command).unwrap();
        let report = tokio::time::timeout(
            Duration::from_secs(5),
            collect_inspection(&mut child, SCRIPT),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            report.installation,
            svode_install::host_inspection::HostInstallation::Absent
        );
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_rejected_login_keeps_the_original_ssh_diagnostic() {
        use std::process::Stdio;
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args([
                "-c",
                "printf 'HOST IDENTIFICATION HAS CHANGED' >&2; exit 255",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = ProcessTree::spawn_without_terminal(&mut command).unwrap();
        let oversized_input = "x".repeat(256 * 1024);
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            collect_inspection(&mut child, &oversized_input),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.code, "SSH_FAILED");
        assert_eq!(error.message, "HOST IDENTIFICATION HAS CHANGED");
    }

    #[tokio::test]
    async fn replies_belong_only_to_the_current_attempt_and_prompt() {
        let attempts = Attempts::default();
        let (mut old, _old_actions) = attempts.begin("settings", "old");
        let (old_prompt, old_reply) = attempts
            .prompt("settings", "old", askpass::PromptKind::Secret)
            .unwrap();
        let _new = attempts.begin("settings", "new");
        old.changed().await.unwrap();
        assert!(*old.borrow());
        assert!(old_reply.await.is_err());
        let (prompt, reply) = attempts
            .prompt("settings", "new", askpass::PromptKind::Confirm)
            .unwrap();
        for (owner, attempt, request) in [
            ("other-window", "new", prompt.as_str()),
            ("settings", "old", old_prompt.as_str()),
            ("settings", "new", old_prompt.as_str()),
        ] {
            assert!(
                attempts
                    .answer(owner, attempt, request, "yes".into())
                    .is_err()
            );
        }
        assert!(
            attempts
                .answer("settings", "new", &prompt, "no".into())
                .is_err()
        );
        attempts
            .answer("settings", "new", &prompt, "yes".into())
            .unwrap();
        assert_eq!(reply.await.unwrap(), "yes\n");
        assert!(
            attempts
                .answer("settings", "new", &prompt, "yes".into())
                .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn releasing_the_window_terminates_its_owned_process_tree() {
        let attempts = Attempts::default();
        let _cancel = attempts.begin("settings", "attempt");
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", "sleep 60 & wait"]);
        let mut tree = ProcessTree::spawn_without_terminal(&mut command).unwrap();
        attempts
            .set_stop("settings", "attempt", tree.stop())
            .unwrap();
        attempts.release_webview("settings");
        let status = tokio::time::timeout(Duration::from_secs(5), tree.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(!status.success());
    }

    #[tokio::test]
    async fn only_the_current_view_in_the_owning_attempt_can_authorize_an_action() {
        let attempts = Attempts::default();
        let (_cancel, mut actions) = attempts.begin("settings", "attempt");
        attempts
            .publish_view("settings", "attempt", "view")
            .unwrap();
        assert!(
            attempts
                .request("other", "attempt", "view", Action::Refresh)
                .is_err()
        );
        assert!(
            attempts
                .request("settings", "attempt", "old", Action::Refresh)
                .is_err()
        );
        attempts
            .request(
                "settings",
                "attempt",
                "view",
                Action::Install {
                    archive: "archive.tar.gz".into(),
                },
            )
            .unwrap();
        assert!(
            attempts
                .request("settings", "attempt", "view", Action::Refresh)
                .is_err()
        );
        assert!(matches!(actions.recv().await, Some(Action::Install { .. })));
    }

    #[tokio::test]
    async fn cancellation_releases_waiting_input_and_rejects_late_reply() {
        let attempts = Attempts::default();
        let (mut cancel, _actions) = attempts.begin("settings", "attempt");
        let (prompt, answer) = attempts
            .prompt("settings", "attempt", askpass::PromptKind::Secret)
            .unwrap();
        attempts.release_webview("settings");
        cancel.changed().await.unwrap();
        assert!(answer.await.is_err());
        assert!(
            attempts
                .answer("settings", "attempt", &prompt, "secret".to_owned())
                .is_err()
        );
    }
}
