//! One native Agent client for stdio and the host connection diagnostics.
//! Probes use the same OS-private transport, context and origin checks.
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::{
    channel::{ChannelClient, ChannelError},
    framing::FrameError,
    local::{AgentConnectError, Placement, ShortTopology, connect_agent_with_context},
};
use serde_json::{Map, Value};
use svode_protocol::{AgentHelloContext, Rejection, RuntimeError, ShortTopologyContext};
use svode_tools::dispatch::{call_tool, decode};
use svode_tools::error::ToolError;
use svode_tools::host::{RequestTarget, ToolHost};
use svode_tools::result::ToolCallResult;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const SHORT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn protocol() -> String {
    format!("svode-agent-r2-generation-{}", svode_protocol::GENERATION)
}

/// Launch inputs must not be re-resolved after a server replacement.
pub struct AgentLaunch {
    config: std::path::PathBuf,
    context: AgentHelloContext,
}

impl AgentLaunch {
    pub fn capture() -> Result<Self, ToolError> {
        let config = svode_core::runtime::device::config_dir().ok_or_else(|| {
            ToolError::new(
                "RUNTIME_UNAVAILABLE",
                "Svode config directory is unavailable",
            )
        })?;
        Ok(Self {
            config,
            context: process_context()?,
        })
    }

    pub fn managed(&self) -> bool {
        self.context.managed_token.is_some()
    }

    pub async fn connect(&self, build: &str) -> Result<ChannelClient, ToolError> {
        svode_connect::guard_runtime_ingress()
            .map_err(|error| ToolError::new(error.code, error.message))?;
        connect_context(&self.config, build, self.context.clone()).await
    }
}

/// Observe a transition without recovering it or activating a runtime.
pub fn installation_changing() -> bool {
    svode_install::Layout::user()
        .and_then(|layout| layout.inspect_installation())
        .is_err_and(|error| error.code == "INSTALL_UPDATE_IN_PROGRESS")
}

pub async fn connect(build: &str) -> Result<ChannelClient, ToolError> {
    AgentLaunch::capture()?.connect(build).await
}

async fn connect_context(
    config: &Path,
    build: &str,
    context: AgentHelloContext,
) -> Result<ChannelClient, ToolError> {
    connect_agent_with_context(config, Placement::Standalone, build, context)
        .await
        .map_err(|error| match error {
            AgentConnectError::Channel(error) => channel_error(error),
            AgentConnectError::WrongProjection => ToolError::new(
                "PROJECTION_DENIED",
                "The runtime did not authenticate an Agent connection",
            ),
            AgentConnectError::Transport(error) => {
                ToolError::new("RUNTIME_UNAVAILABLE", error.to_string())
            }
        })
}

fn managed_token() -> Result<Option<String>, ToolError> {
    // A present invalid credential must never become tokenless. This
    // includes non-Unicode OS values and the retained legacy Routine
    // origin (which the new server cannot confirm as a managed token).
    use svode_tools::host::{MANAGED_AGENT_TOKEN_ENV, ROUTINE_CALLER_TOKEN_ENV};
    let token = [MANAGED_AGENT_TOKEN_ENV, ROUTINE_CALLER_TOKEN_ENV]
        .into_iter()
        .find_map(|key| std::env::var_os(key).filter(|token| !token.is_empty()));
    token
        .map(|token| {
            token.into_string().map_err(|_| {
                ToolError::new(
                    "AGENT_CALLER_ORIGIN_UNVERIFIED",
                    "The managed Agent credential is invalid.",
                )
            })
        })
        .transpose()
}

fn process_context() -> Result<AgentHelloContext, ToolError> {
    use svode_tools::host::MCP_PROJECT_PATH_ENV;

    let managed_token = managed_token()?;
    if managed_token.is_some() {
        // The live server is the sole source of a managed project's
        // identity. Unmanaged caller paths cannot affect that selection.
        return Ok(AgentHelloContext {
            managed_token,
            ..Default::default()
        });
    }
    let project_path = std::env::var_os(MCP_PROJECT_PATH_ENV)
        .map(|path| {
            path.into_string().map_err(|_| {
                ToolError::new(
                    "PROJECT_PATH_NOT_ACCESSIBLE",
                    "The explicit project path is not valid text.",
                )
            })
        })
        .transpose()?;
    let caller_cwd = std::env::current_dir()
        .map_err(|_| {
            ToolError::new(
                "CALLER_CWD_NOT_ACCESSIBLE",
                "The caller's current directory is unavailable.",
            )
        })?
        .into_os_string()
        .into_string()
        .map_err(|_| {
            ToolError::new(
                "CALLER_CWD_NOT_ACCESSIBLE",
                "The caller's current directory is not valid text.",
            )
        })?;
    Ok(AgentHelloContext {
        managed_token,
        project_path,
        caller_cwd: Some(caller_cwd),
        ..Default::default()
    })
}

/// Existing protected sources cannot lazily replace or create operational
/// history when accessed by a short standalone reader or writer.
pub fn guard_standalone_routine_storage(host: &svode_tools::standalone::StandaloneHost) {
    if svode_core::runtime::device::config_dir()
        .as_deref()
        .is_some_and(crate::local::has_protected_state)
    {
        host.require_existing_routine_store();
    }
}

pub fn is_topology_tool(name: &str) -> bool {
    matches!(name, "create_project" | "create_space")
}

/// A long-lived CLI-style session must keep the original physical sources
/// even if a path is replaced before its first server call.
#[derive(Clone)]
pub struct FrozenToolTarget {
    target: RequestTarget,
    project: Arc<same_file::Handle>,
    space: Arc<same_file::Handle>,
}

impl FrozenToolTarget {
    pub fn new(target: RequestTarget) -> Result<Self, ToolError> {
        let project = Arc::new(same_file::Handle::from_path(&target.project_path)?);
        let space = Arc::new(same_file::Handle::from_path(&target.default_space_path)?);
        let frozen = Self {
            target,
            project,
            space,
        };
        frozen.current()?;
        Ok(frozen)
    }

    pub fn current(&self) -> Result<&RequestTarget, ToolError> {
        self.observed_context()?;
        Ok(&self.target)
    }

    fn observed_context(&self) -> Result<svode_protocol::ActiveProjectContext, ToolError> {
        let stale = || {
            ToolError::new(
                "PROJECT_UNAVAILABLE",
                "The session's original project or Space is no longer available.",
            )
        };
        let current = super::context::build_context(
            self.target.project_path.clone(),
            self.target.default_space_id.clone(),
            Some(self.target.default_space_path.clone()),
        )
        .map_err(|_| stale())?;
        let displayed = |path: &str| svode_core::system_path::user_facing_path(Path::new(path));
        let matches_handle = |path: &str, expected: &same_file::Handle| {
            same_file::Handle::from_path(path).is_ok_and(|handle| &handle == expected)
        };
        if !matches_handle(&self.target.project_path, &self.project)
            || !matches_handle(&self.target.default_space_path, &self.space)
            || current.project_path != displayed(&self.target.project_path)
            || current.active_space_id != self.target.default_space_id
            || current.active_space_path != displayed(&self.target.default_space_path)
        {
            return Err(stale());
        }
        Ok(current)
    }
}

pub enum TopologyResult {
    Direct(ToolCallResult),
    Owner(ToolCallResult),
}

/// An idle owner serves a single call, with neither a listener nor a
/// recovery worker. Session delivery and Git authorization remain local.
async fn short_create(
    host: &impl ToolHost,
    target: Option<&FrozenToolTarget>,
    name: &str,
    args: Value,
    runtime: Arc<crate::identity::RuntimeHost>,
    owner: crate::local::LocalOwner,
) -> Result<ToolCallResult, ToolError> {
    use crate::lifecycle::{
        BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
        Work,
    };
    use crate::project_runtime::ProjectRuntime;
    let unavailable =
        |error: &dyn std::fmt::Display| ToolError::new("RUNTIME_UNAVAILABLE", error.to_string());
    svode_tools::dispatch::check_tool(host, name)?;
    let git = host
        .git_host()
        .ok_or_else(|| unavailable(&"Git host unavailable"))?;
    let (projects, lifecycle) = ProjectRuntime::prepared_startup_recovery(
        runtime.clone(),
        owner.clone(),
        Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Foreground,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::ForegroundProcess,
            action: OwnerAction::ConnectExplicitly,
        },
    )
    .map_err(|e| unavailable(&e))?;
    let result = async {
        projects
            .prove_clean_startup()
            .await
            .map_err(|e| unavailable(&e))?;
        let claim = match target {
            Some(target) => Some(Arc::new(
                projects
                    .prepare_local_mcp_claim(&target.observed_context()?)
                    .await
                    .map_err(|e| unavailable(&e))?,
            )),
            None => None,
        };
        let recheck = || async {
            target.map(FrozenToolTarget::current).transpose()?;
            if let Some(claim) = &claim {
                projects
                    .recheck_local_mcp_claim(claim)
                    .map_err(|e| unavailable(&e))?;
            }
            Ok::<_, ToolError>(())
        };
        let git_runtime = host.read_runtime().git;
        svode_tools::dispatch::creation_call(
            host,
            target.map(FrozenToolTarget::current).transpose()?,
            name,
            args,
            |request| async {
                let _work = lifecycle
                    .admit(Work::Operation {
                        operation: name.to_owned(),
                        address: svode_protocol::RequestAddress::Host,
                    })
                    .map_err(|_| unavailable(&"Project creation was not admitted"))?;
                crate::project_provisioning::create_project_result(
                    &projects,
                    &owner,
                    runtime.config_dir(),
                    git_runtime,
                    git,
                    request,
                    |_| Ok(()),
                    recheck(),
                )
                .await
            },
            |request| async {
                let claim = claim
                    .as_ref()
                    .ok_or_else(|| unavailable(&"Missing project claim"))?;
                let _work = lifecycle
                    .admit_local_mcp_space_creation(&projects, claim.clone())
                    .map_err(|e| unavailable(&e))?;
                crate::spaces::create_space_checked(
                    &projects,
                    git_runtime,
                    git,
                    request,
                    svode_core::project::space::CreationVersioning::Manual,
                    claim.is_ephemeral().then_some(claim.as_ref()),
                    recheck(),
                )
                .await
            },
        )
        .await
    }
    .await;
    projects.routines().close_all().await;
    result
}

pub async fn call_short_topology(
    host: &impl ToolHost,
    target: Option<&FrozenToolTarget>,
    name: &str,
    args: Value,
    session: bool,
) -> Result<TopologyResult, ToolError> {
    if !is_topology_tool(name) {
        return Err(ToolError::new("UNKNOWN_TOOL", "Expected a topology tool"));
    }
    if managed_token()?.is_some() {
        return Err(ToolError::new(
            "AGENT_CALLER_ORIGIN_UNVERIFIED",
            "A managed Agent must use its runtime connection for provisioning.",
        ));
    }
    let Some(config) = svode_core::runtime::device::config_dir() else {
        let target = target.map(FrozenToolTarget::current).transpose()?;
        return Ok(TopologyResult::Direct(
            call_tool(host, target, name, args).await,
        ));
    };
    let unavailable = |message: String| ToolError::new("RUNTIME_UNAVAILABLE", message);
    match crate::local::short_topology(&config)
        .await
        .map_err(|error| unavailable(error.to_string()))?
    {
        ShortTopology::Legacy(_publication) => {
            let target = target.map(FrozenToolTarget::current).transpose()?;
            return Ok(TopologyResult::Direct(
                call_tool(host, target, name, args).await,
            ));
        }
        ShortTopology::Idle(runtime, owner, _publication) => {
            // Keep the entire startup proof out of the caller's stdio future.
            return Box::pin(short_create(host, target, name, args, runtime, owner))
                .await
                .map(TopologyResult::Direct);
        }
        ShortTopology::Active => {}
    }
    let (client, tool) = tokio::time::timeout(SHORT_CONNECT_TIMEOUT, async {
        let short_topology = ShortTopologyContext {
            session,
            target: target.map(FrozenToolTarget::observed_context).transpose()?,
        };
        let client = connect_context(
            &config,
            host.version(),
            AgentHelloContext {
                short_topology: Some(short_topology),
                ..Default::default()
            },
        )
        .await?;
        crate::local::control::verify_agent_owner(&config, &client)
            .await
            .map_err(|error| unavailable(error.to_string()))?;
        let tool = client
            .agent_catalogue()
            .await
            .map_err(channel_error)?
            .into_iter()
            .find(|tool| tool.definition["name"].as_str() == Some(name))
            .ok_or_else(|| {
                ToolError::new(
                    "MODE_UNAVAILABLE",
                    "The current owner does not serve this topology tool",
                )
            })?;
        Ok::<_, ToolError>((client, tool))
    })
    .await
    .map_err(|_| unavailable("Server topology connection timed out".into()))??;
    target.map(FrozenToolTarget::current).transpose()?;
    let args = decode::<Map<String, Value>>(args)?;
    let result = client
        .call(tool.address, name, args)
        .await
        .map_err(|error| call_error(error, false))?;
    let unknown = || {
        channel_error(ChannelError::Operation(
            RuntimeError::OperationOutcomeUnknown,
        ))
    };
    let result: ToolCallResult = serde_json::from_value(result).map_err(|_| unknown())?;
    if result.content.is_empty()
        || !result
            .structured_content
            .as_ref()
            .is_some_and(Value::is_object)
    {
        return Err(unknown());
    }
    Ok(TopologyResult::Owner(result))
}

// Once a mutation was dispatched, a lost terminal reply supplies no
// evidence of its source outcome. Callers must never retry it here.
pub fn call_error(error: ChannelError, read_only: bool) -> ToolError {
    if matches!(
        error,
        ChannelError::Closed
            | ChannelError::UnexpectedReply
            | ChannelError::Frame(FrameError::Io(_) | FrameError::Truncated)
    ) {
        return channel_error(ChannelError::Operation(if read_only {
            RuntimeError::RuntimeUnavailable
        } else {
            RuntimeError::OperationOutcomeUnknown
        }));
    }
    channel_error(error)
}

pub fn channel_error(error: ChannelError) -> ToolError {
    match error {
        ChannelError::Operation(RuntimeError::Operation { code, evidence }) => {
            let message = evidence
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(&code);
            let mut error = ToolError::new(&code, message);
            if let Value::Object(mut fields) = evidence {
                fields.remove("code");
                fields.remove("message");
                error.evidence = fields;
            } else {
                error = error.with_evidence("evidence", evidence);
            }
            error
        }
        ChannelError::Rejected(Rejection::IncompatibleGenerations { .. }) => ToolError::new(
            "INCOMPATIBLE_RUNTIME",
            format!("{error}. Restart the agent session."),
        ),
        ChannelError::Operation(error) => {
            let evidence = serde_json::to_value(&error).expect("runtime errors are serializable");
            let code = evidence["class"]
                .as_str()
                .unwrap_or("runtime_error")
                .to_ascii_uppercase();
            let message = if matches!(error, RuntimeError::IncompatibleRuntime { .. }) {
                "Incompatible runtime. Restart the agent session."
            } else {
                evidence
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or(&code)
            };
            ToolError::new(code.clone(), message).with_evidence("runtimeError", evidence)
        }
        ChannelError::Closed | ChannelError::Frame(FrameError::Io(_) | FrameError::Truncated) => {
            ToolError::new("RUNTIME_UNAVAILABLE", error.to_string())
        }
        ChannelError::Cancelled => ToolError::new("RUNTIME_CANCELLED", error.to_string()),
        _ => ToolError::new("RUNTIME_PROTOCOL_ERROR", error.to_string()),
    }
}

/// A doctor probe uses the same R2 client and actual authenticated endpoint.
/// Reaching it does not prove the doctor's Agent origin.
pub async fn probe(build: &str) -> svode_connect::BridgeProbe {
    let (reachable, error) = match tokio::time::timeout(PROBE_TIMEOUT, connect(build)).await {
        Ok(Ok(client)) => {
            let error = match tokio::time::timeout(PROBE_TIMEOUT, client.agent_catalogue()).await {
                Ok(result) => result.err().map(channel_error),
                Err(_) => Some(ToolError::new(
                    "RUNTIME_UNAVAILABLE",
                    "Agent catalogue probe timed out",
                )),
            };
            (true, error)
        }
        Ok(Err(error)) => (false, Some(error)),
        Err(_) => (
            false,
            Some(ToolError::new(
                "RUNTIME_UNAVAILABLE",
                "Agent endpoint probe timed out",
            )),
        ),
    };
    svode_connect::BridgeProbe {
        protocol: protocol(),
        agent: Some(svode_connect::AgentBridgeProbe {
            endpoint_reachable: reachable,
            error_code: error.map(|error| error.code),
        }),
    }
}
