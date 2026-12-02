//! Desktop owns the client login attempt, its prompt and process tree. The
//! host installation policy and pre-consent observation format are owned by
//! svode-install. Only the fixed read-only inspection command is invoked here.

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
use tokio::sync::{oneshot, watch};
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
        report: HostInspection,
        supported: bool,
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
    prompt: Option<(String, askpass::PromptKind, oneshot::Sender<String>)>,
}

impl Active {
    fn cancel(self) {
        if let Some(stop) = self.stop {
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
    fn begin(&self, owner: &str, id: &str) -> watch::Receiver<bool> {
        let (cancel, receiver) = watch::channel(false);
        if let Some(previous) = self.0.lock().unwrap().insert(
            owner.to_owned(),
            Active {
                id: id.to_owned(),
                cancel,
                stop: None,
                prompt: None,
            },
        ) {
            previous.cancel();
        }
        receiver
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
    let cancel = app.state::<Attempts>().begin(&owner, &attempt_id);
    tauri::async_runtime::spawn(async move {
        let result = inspect(&app, &owner, &attempt_id, &address, &events, cancel).await;
        if app
            .state::<Attempts>()
            .finish(&owner, &attempt_id)
            .is_some()
        {
            let event = match result {
                Ok(report) => InspectionEvent::Inspected {
                    supported: supported_target(&report).is_some(),
                    report,
                },
                Err(error) => InspectionEvent::Failed {
                    code: error.code,
                    message: error.message,
                },
            };
            let _ = events.send(event);
        }
    });
    Ok(())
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
    listener: TcpListener,
    token: &str,
    attempts: &Attempts,
    owner: &str,
    id: &str,
    events: &Channel<InspectionEvent>,
) -> Result<HostInspection, SshError> {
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

async fn inspect(
    app: &AppHandle,
    owner: &str,
    id: &str,
    address: &str,
    events: &Channel<InspectionEvent>,
    mut cancel: watch::Receiver<bool>,
) -> Result<HostInspection, SshError> {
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
    // Two random ULIDs make a per-attempt credential, not a persisted login.
    let token = format!("{}{}", Ulid::new(), Ulid::new());
    let helper = std::env::current_exe().map_err(SshError::io)?;
    let mut command = client.command(address);
    command
        .args(["/bin/sh", "-s"])
        .env("SSH_ASKPASS", helper)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env(
            askpass::ENDPOINT_ENV,
            listener.local_addr().map_err(SshError::io)?.to_string(),
        )
        .env(askpass::TOKEN_ENV, &token);
    let attempts = app.state::<Attempts>();
    if *cancel.borrow() {
        return Err(stale());
    }
    let mut tree = ProcessTree::spawn_without_terminal(&mut command).map_err(SshError::io)?;
    attempts.set_stop(owner, id, tree.stop())?;
    // Read both pipes independently of the askpass relay. End of the root,
    // cancellation or a framing limit closes every client process and prompt.
    tokio::select! {
        result = collect_inspection(&mut tree, SCRIPT) => result,
        result = serve_prompts(listener, &token, &attempts, owner, id, events) => result,
        _ = cancel.changed() => Err(stale()),
        _ = tokio::time::sleep(Duration::from_secs(300)) => Err(SshError::new("SSH_TIMEOUT", "Timed out waiting for the host inspection. Retry the connection.")),
    }
}

async fn collect_inspection(
    tree: &mut ProcessTree,
    script: &str,
) -> Result<HostInspection, SshError> {
    let mut stdin = tree.child().stdin.take().expect("SSH stdin");
    let stdout = tree.child().stdout.take().expect("SSH stdout");
    let stderr = tree.child().stderr.take().expect("SSH stderr");

    let write = async move {
        let result = stdin.write_all(script.as_bytes()).await;
        // Closing the pipe is what sends EOF to /bin/sh -s on the host.
        drop(stdin);
        // Preserve OpenSSH stderr if it rejected the login before accepting
        // this input (and therefore also closed its stdin).
        Ok(result)
    };
    let (status, write_result, output, diagnostics) = tokio::try_join!(
        tree.wait(),
        write,
        bounded(stdout, MAX_OUTPUT),
        bounded(stderr, 64 * 1024)
    )
    .map_err(SshError::io)?;
    if !status.success() {
        let detail = String::from_utf8_lossy(&diagnostics).trim().to_owned();
        return Err(SshError::new(
            "SSH_FAILED",
            if detail.is_empty() {
                "The SSH process ended before the host inspection".to_owned()
            } else {
                detail
            },
        ));
    }
    write_result.map_err(SshError::io)?;
    parse(&output).map_err(|error| SshError::new(error.code, error.message))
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
        let mut old = attempts.begin("settings", "old");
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
    async fn cancellation_releases_waiting_input_and_rejects_late_reply() {
        let attempts = Attempts::default();
        let mut cancel = attempts.begin("settings", "attempt");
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
