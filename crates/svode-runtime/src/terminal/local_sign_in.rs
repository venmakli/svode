//! The private, OS-local provider sign-in surface. The process, output tail,
//! and writer grant use the same TerminalManager as project terminals, but
//! there is no project address, catalogue row or cross-device takeover.
use super::*;
use crate::channel::{RequestAddress, ResolvedAddress};
use crate::identity::RuntimeHost;
use crate::lifecycle::{Lifecycle, Work};
use crate::registry::{
    ChannelReply, Invocation, OperationMembership, decode_parameters, encode_result,
};
use crate::{ChannelCapability, ChannelRegistry, RuntimeError};
use serde_json::Value;
use svode_agents::host::AgentSetupHost;
use svode_agents::registry::AdapterRuntimeRegistry;
use svode_core::agent_adapters::resolve_space_executable;

pub const START: &str = svode_protocol::routing::operations::local_agent_sign_in_start.name;
pub const WRITE: &str = svode_protocol::routing::operations::local_agent_sign_in_write.name;
pub const RESIZE: &str = svode_protocol::routing::operations::local_agent_sign_in_resize.name;
pub const CLOSE: &str = svode_protocol::routing::operations::local_agent_sign_in_close.name;
pub const PATHS: &str = svode_protocol::routing::operations::local_agent_sign_in_paths.name;
pub const RESOURCES: &str = svode_protocol::routing::operations::local_agent_sign_in_resources.name;

const OPERATIONS: OperationMembership = crate::registry::manual::LOCAL_AGENT_SIGN_IN.membership();

/// Both the compatibility Desktop and the prepared host use these exact
/// local arguments and executable resolution. No remote provider guesses.
pub async fn plan_sign_in(
    setup: &AgentSetupHost,
    agent: AgentAdapterKind,
) -> Result<(String, String, Vec<String>), AppError> {
    let target = setup.settings_target().await?;
    let executable = resolve_space_executable(
        agent,
        &target.cwd,
        &target.cwd,
        target.search_path.as_deref(),
    )
    .ok_or_else(|| AppError::AgentCliNotFound(agent.executable().to_string()))?;
    let args = AdapterRuntimeRegistry
        .sign_in_arguments(agent)
        .ok_or_else(|| {
            AppError::General(format!("{} has no sign-in command", agent.display_name()))
        })?;
    Ok((
        target.cwd.to_string_lossy().into_owned(),
        executable.to_string_lossy().into_owned(),
        args,
    ))
}

/// Private login work ends when the provider command exits, not when an
/// idle interactive shell eventually receives Done. Keep the existing login
/// shell environment and exact provider arguments, but settle its hold.
fn local_sign_in_input(shell: TerminalShellKind, program: &str, args: &[String]) -> String {
    let command = quote_agent_shell_command(program, args);
    let command = match shell {
        TerminalShellKind::Posix => format!("exec {command}"),
        TerminalShellKind::PowerShell => format!("& {command}; exit $LASTEXITCODE"),
        TerminalShellKind::Cmd => format!("{command} & exit /b"),
    };
    format!("{command}{}", shell_submit_sequence())
}

/// EOF is not itself proof that the provider returned. Keep the child in
/// the manager while waiting so an explicit cancellation or Stop can still
/// reach it. Do not hold the shared sessions lock while waiting.
pub(super) fn settle_private_sign_in(
    sessions: &Mutex<HashMap<String, TerminalProcess>>,
    panels: &PanelRegistry,
    pty_id: &str,
) {
    let (mut process, mut outcome) = loop {
        {
            let mut sessions = sessions.lock().unwrap();
            let Some(process) = sessions.get_mut(pty_id) else {
                return;
            };
            match process.child.try_wait() {
                Ok(None) => {}
                outcome => {
                    let process = sessions.remove(pty_id).expect("same pending sign-in");
                    break (process, outcome);
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    };
    if outcome.is_err() {
        // The process owner still reaches the child on failure to observe
        // it. Use the ordinary terminal stop and wait before dropping work.
        process.input.close();
        let _ = process.child.kill();
        outcome = process.child.wait().map(Some);
    }
    let session = process.session.clone();
    let error = match outcome {
        Ok(Some(status)) if status.success() => None,
        Ok(Some(status)) => Some(format!(
            "Agent sign-in command exited with code {}",
            status.exit_code()
        )),
        _ => Some("Agent sign-in completion could not be observed".into()),
    };
    // Release accepted work before publishing the actual completion.
    drop(process);
    if let Some(entry) = panels.lock().unwrap().get_mut(pty_id) {
        if let Some(error) = error {
            entry.private_exit_error = Some(error.clone());
            entry.error(error);
        }
        entry.ended = Some(session);
        entry.end();
    }
}

impl TerminalManager {
    async fn start_local_sign_in(
        &self,
        setup: &AgentSetupHost,
        lifecycle: &Lifecycle,
        owner: Uuid,
        agent: AgentAdapterKind,
        on_finished: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<TerminalSession, RuntimeError> {
        // An explicit repeat opens the same still-running attempt; it never
        // submits a second login command (including after a lost response).
        let _admission = self.lock_reentry().await;
        let origin = TerminalOrigin::LocalSignIn { owner, agent };
        {
            let sessions = self.sessions.lock().unwrap();
            let mut panels = self.panels.lock().unwrap();
            if let Some(session) = panels
                .iter()
                .filter(|(_, entry)| entry.owner.origin == origin)
                .find_map(|(id, _)| sessions.get(id).map(|p| p.session.clone()))
            {
                return Ok(session);
            }
            // The reader may have retired the process handle while waiting
            // for actual settlement. Do not launch a replacement in that gap.
            if panels
                .values()
                .any(|entry| entry.owner.origin == origin && entry.ended.is_none())
            {
                return Err(RuntimeError::RuntimeUnavailable);
            }
            panels.retain(|_, entry| entry.owner.origin != origin);
        }
        let (cwd, program, args) = plan_sign_in(setup, agent).await?;
        let work = lifecycle.admit_channel_work(
            Work::Operation {
                operation: START.into(),
                address: RequestAddress::Host,
            },
            &OPERATIONS,
        )?;
        let manager = self.clone();
        super::operations::blocking(move || {
            let session = manager.spawn_with_mcp_context(
                TerminalHost {
                    finished: Arc::new(move |_, _| on_finished()),
                    ..Default::default()
                },
                cwd,
                None,
                None,
                DEFAULT_AGENT_TERMINAL_COLS,
                DEFAULT_AGENT_TERMINAL_ROWS,
                None,
                Some(PanelOwner {
                    origin,
                    space_id: None,
                    name: agent.display_name().into(),
                    kind: TerminalViewKind::SignIn,
                    attempt_id: None,
                }),
                Some(work),
            )?;
            let initial =
                local_sign_in_input(manager.shell_kind(&session.pty_id)?, &program, &args);
            if let Err(error) = manager.write(&session.pty_id, &initial) {
                let _ = manager.kill(&session.pty_id);
                return Err(error);
            }
            Ok(session)
        })
        .await
        .map_err(Into::into)
    }

    fn sign_in_origin(&self, owner: Uuid, pty: &str) -> Result<TerminalOrigin, AppError> {
        self.panels
            .lock()
            .unwrap()
            .get(pty)
            .and_then(|entry| match &entry.owner.origin {
                origin @ TerminalOrigin::LocalSignIn { owner: actual, .. } if *actual == owner => {
                    Some(origin.clone())
                }
                _ => None,
            })
            .ok_or_else(|| session_not_found(pty))
    }

    pub fn open_local_sign_in(
        &self,
        client: TerminalClient,
        pty: &str,
        after: u64,
    ) -> Result<PanelSubscription, AppError> {
        let origin = self.sign_in_origin(client.device, pty)?;
        // The live, OS-local renderer retains its original unbounded active
        // delivery; only detached history has the common bounded tail.
        self.attach_origin(&origin, pty, client, after, true)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartParameters {
    agent: AgentAdapterKind,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Access {
    pty_id: String,
    grant: Uuid,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WriteParameters {
    pty_id: String,
    grant: Uuid,
    data: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResizeParameters {
    pty_id: String,
    grant: Uuid,
    cols: u16,
    rows: u16,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CloseParameters {
    pty_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PathsParameters {
    pty_id: String,
    grant: Uuid,
    paths: Vec<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResourceParameters {
    pty_id: String,
    grant: Uuid,
    resources: Vec<TerminalResourcePath>,
}

impl ChannelRegistry {
    /// Installed only on the OS-authenticated bare Interface channel. The
    /// server supplies host/owner/connection, never the supplied parameters.
    pub fn with_local_sign_in(
        mut self,
        setup: AgentSetupHost,
        manager: TerminalManager,
        runtime: Arc<RuntimeHost>,
        connection: String,
        on_finished: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let lifecycle = self
            .lifecycle
            .clone()
            .expect("local sign-in needs lifecycle");
        let owner = runtime.identity().owner().device_id;
        self.push(ChannelCapability {
            capability: crate::registry::manual::LOCAL_AGENT_SIGN_IN.capability,
            select: OPERATIONS,
            dispatch: Box::new(move |name, invocation| {
                let (setup, manager, runtime, connection, lifecycle) = (
                    setup.clone(),
                    manager.clone(),
                    runtime.clone(),
                    connection.clone(),
                    lifecycle.clone(),
                );
                let name = name.to_owned();
                let on_finished = on_finished.clone();
                Box::pin(async move {
                    let Invocation::Channel {
                        params,
                        address: ResolvedAddress::Host,
                        ..
                    } = invocation
                    else {
                        return Err(RuntimeError::AddressDenied);
                    };
                    let params = Value::Object(params);
                    let authorize = |access: &Access| -> Result<TerminalOrigin, AppError> {
                        let origin = manager.sign_in_origin(owner, &access.pty_id)?;
                        manager.grant(&origin, &access.pty_id, &connection, access.grant)?;
                        Ok(origin)
                    };
                    let encoded = match name.as_str() {
                        START => {
                            let StartParameters { agent } = decode_parameters(params)?;
                            encode_result(
                                manager
                                    .start_local_sign_in(
                                        &setup,
                                        &lifecycle,
                                        owner,
                                        agent,
                                        on_finished,
                                    )
                                    .await?,
                                true,
                            )
                            .await?
                        }
                        WRITE => {
                            let WriteParameters {
                                pty_id,
                                grant,
                                data,
                            } = decode_parameters(params)?;
                            let origin = manager.sign_in_origin(owner, &pty_id)?;
                            manager
                                .write_attached(&origin, &pty_id, &connection, grant, data)?
                                .await?;
                            encode_result((), true).await?
                        }
                        RESIZE => {
                            let ResizeParameters {
                                pty_id,
                                grant,
                                cols,
                                rows,
                            } = decode_parameters(params)?;
                            let origin = manager.sign_in_origin(owner, &pty_id)?;
                            super::operations::blocking(move || {
                                manager.resize_attached(
                                    &origin,
                                    &pty_id,
                                    &connection,
                                    grant,
                                    cols,
                                    rows,
                                )
                            })
                            .await?;
                            encode_result((), true).await?
                        }
                        CLOSE => {
                            let CloseParameters { pty_id } = decode_parameters(params)?;
                            let _admission = manager.lock_reentry().await;
                            manager.sign_in_origin(owner, &pty_id)?;
                            // Explicit cancellation is independent of whether
                            // this owner has already attached its renderer.
                            let manager = manager.clone();
                            super::operations::blocking(move || manager.kill(&pty_id)).await?;
                            encode_result((), true).await?
                        }
                        PATHS => {
                            let PathsParameters {
                                pty_id,
                                grant,
                                paths,
                            } = decode_parameters(params)?;
                            authorize(&Access {
                                pty_id: pty_id.clone(),
                                grant,
                            })?;
                            encode_result(manager.prepare_paths(&pty_id, paths)?, true).await?
                        }
                        RESOURCES => {
                            let ResourceParameters {
                                pty_id,
                                grant,
                                resources,
                            } = decode_parameters(params)?;
                            authorize(&Access {
                                pty_id: pty_id.clone(),
                                grant,
                            })?;
                            // Resolve registered exact project and Space on the
                            // host before ordinary device path quoting.
                            for resource in &resources {
                                let target = TerminalProject::resolve(
                                    runtime.config_dir(),
                                    runtime.identity().machine.id,
                                    runtime.identity().instance_id,
                                    &resource.project_path,
                                )?;
                                resolve_terminal_space(target.root(), &resource.space_path)?;
                            }
                            encode_result(manager.prepare_resource_paths(&pty_id, resources)?, true)
                                .await?
                        }
                        _ => return Err(RuntimeError::CapabilityUnavailable),
                    };
                    Ok(ChannelReply {
                        encoded,
                        stop: None,
                    })
                })
            }),
            routine_outcome: None,
            authorize_outcome: Box::new(|_| {
                Box::pin(async { Err(RuntimeError::CapabilityUnavailable) })
            }),
        });
        self
    }
}
