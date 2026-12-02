//! Desktop owns the client login attempt, its prompt and process tree. The
//! host installation policy and pre-consent observation format are owned by
//! svode-install. A retained interactive attempt owns the connection until dismissed.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use svode_core::process::{ProcessTree, TreeStop};
use svode_install::host_inspection::HostInspection;
use svode_install::portable_inspection::{MAX_OUTPUT, SCRIPT, parse, supported_target};
use tauri::{AppHandle, Manager, Webview, ipc::Channel};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};

use super::installation::{self, Action, InstallOffer, UpdateWork};
use ulid::Ulid;

use super::{askpass, client};

#[derive(Debug, Serialize)]
pub(crate) struct SshError {
    code: &'static str,
    message: String,
}

impl SshError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn io(error: std::io::Error) -> Self {
        Self::new("SSH_FAILED", error.to_string())
    }
}

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum InspectionEvent {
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
        offer: Option<InstallOffer>,
        notice: Option<String>,
        #[serde(rename = "changeAttempted")]
        change_attempted: bool,
        update: Option<UpdateWork>,
    },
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
    events: Channel<InspectionEvent>,
) -> Result<(), SshError> {
    if !client::valid_address(&address) || attempt_id.len() > 128 || attempt_id.is_empty() {
        return Err(SshError::new(
            "SSH_INVALID_ADDRESS",
            "Enter an SSH alias or user@host, without options or a path",
        ));
    }
    let app = webview.app_handle().clone();
    let owner = webview.label().to_owned();
    let (cancel, actions) = app.state::<Attempts>().begin(&owner, &attempt_id);
    tauri::async_runtime::spawn(async move {
        let result = run_attempt(
            &app,
            &owner,
            &attempt_id,
            &address,
            &events,
            cancel,
            actions,
        )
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
    client: client::Client,
    listener: TcpListener,
    token: String,
    cancel: watch::Receiver<bool>,
    #[cfg(unix)]
    master: Option<ProcessTree>,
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
                if self.client.master_ready() {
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
        self.master = Some(tree);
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

    async fn inspect(&mut self) -> Result<HostInspection, SshError> {
        let output = self
            .run("/bin/sh -s", SCRIPT.as_bytes(), MAX_OUTPUT)
            .await?;
        parse(&output.success()?).map_err(|error| SshError::new(error.code, error.message))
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
        client,
        listener,
        token: format!("{}{}", Ulid::new(), Ulid::new()),
        cancel,
        #[cfg(unix)]
        master: None,
    };
    #[cfg(unix)]
    session.open_master().await?;
    let mut report = session.inspect().await?;
    let client_version = app.package_info().version.to_string();
    let mut notice = None;
    let mut change_attempted = false;
    let mut update = None;
    loop {
        let offer = installation::offer(&report, &client_version);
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
                pending_update: installation::pending_standalone(&report),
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
        match action {
            Action::Refresh => {
                report = session.inspect().await?;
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
                if !installation::pending_standalone(&report) {
                    return Err(stale());
                }
                report = session.inspect().await?;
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
                }
            }
            Action::ConfirmUpdate { confirmation } => {
                if !installation::pending_standalone(&report)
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
                if installation::pending_standalone(&report) {
                    match read_work(&mut session, &mut report).await {
                        Ok(work) => update = work,
                        Err(error) => notice = Some(error.message),
                    }
                }
            }
        }
    }
}

async fn read_work(
    session: &mut Session<'_>,
    report: &mut HostInspection,
) -> Result<Option<UpdateWork>, SshError> {
    let output = session
        .run(installation::STATUS_COMMAND, &[], MAX_OUTPUT)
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

struct CommandOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    write_result: std::io::Result<()>,
}

impl CommandOutput {
    fn success(self) -> Result<Vec<u8>, SshError> {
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

async fn collect_command(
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
