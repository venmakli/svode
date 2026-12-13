//! One native Agent client for stdio and the host connection diagnostics.
//! Probes use the same OS-private transport, context and origin checks.
use std::time::Duration;

use crate::{
    RuntimeError,
    channel::{AgentHelloContext, ChannelClient, ChannelError, Rejection},
    framing::FrameError,
    local::{AgentConnectError, Placement, connect_agent_with_context},
};
use serde_json::Value;
use svode_tools::error::ToolError;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub fn protocol() -> String {
    format!("svode-agent-r2-generation-{}", crate::channel::GENERATION)
}

pub async fn connect(build: &str) -> Result<ChannelClient, ToolError> {
    // Also guard direct diagnostic consumers (doctor/status), not just the
    // stdio entry point. A probe never joins pending legacy retirement.
    svode_connect::guard_runtime_ingress()
        .map_err(|error| ToolError::new(error.code, error.message))?;
    let config = svode_core::runtime::device::config_dir().ok_or_else(|| {
        ToolError::new(
            "RUNTIME_UNAVAILABLE",
            "Svode config directory is unavailable",
        )
    })?;
    connect_agent_with_context(&config, Placement::Standalone, build, process_context()?)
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

fn process_context() -> Result<AgentHelloContext, ToolError> {
    // A present invalid credential must never become tokenless. This
    // includes non-Unicode OS values and the retained legacy Routine
    // origin (which the new server cannot confirm as a managed token).
    use svode_tools::host::{
        MANAGED_AGENT_TOKEN_ENV, MCP_PROJECT_PATH_ENV, ROUTINE_CALLER_TOKEN_ENV,
    };
    let token = [MANAGED_AGENT_TOKEN_ENV, ROUTINE_CALLER_TOKEN_ENV]
        .into_iter()
        .find_map(|key| std::env::var_os(key).filter(|token| !token.is_empty()));
    let managed_token = token
        .map(|token| {
            token.into_string().map_err(|_| {
                ToolError::new(
                    "AGENT_CALLER_ORIGIN_UNVERIFIED",
                    "The managed Agent credential is invalid.",
                )
            })
        })
        .transpose()?;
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
    })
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
        ChannelError::Operation(error) => {
            let evidence = serde_json::to_value(&error).expect("runtime errors are serializable");
            let code = evidence["class"]
                .as_str()
                .unwrap_or("runtime_error")
                .to_ascii_uppercase();
            let message = evidence
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(&code);
            ToolError::new(code.clone(), message).with_evidence("runtimeError", evidence)
        }
        ChannelError::Rejected(Rejection::IncompatibleGenerations { .. }) => {
            ToolError::new("INCOMPATIBLE_RUNTIME", error.to_string())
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
        discovery_file: None,
        discovery_present: false,
        desktop_reachable: false,
        agent: Some(svode_connect::AgentBridgeProbe {
            endpoint_reachable: reachable,
            error_code: error.map(|error| error.code),
        }),
    }
}
