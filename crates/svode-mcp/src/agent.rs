//! Stdio adapter for the existing native R2 Agent channel. The accepting
//! owner issues the catalogue and addresses; this process forwards the
//! launch's context once and never reconnects or falls back to another runtime.
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_runtime::{
    RuntimeError,
    channel::{AgentHelloContext, AgentTool, ChannelClient, ChannelError, Rejection},
    framing::FrameError,
    local::{AgentConnectError, Placement, connect_agent_with_context},
};
use svode_tools::error::ToolError;

use crate::{MCP_VERSION, control, protocol::IpcResponse, stdio};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const SESSION_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn protocol() -> String {
    format!(
        "svode-agent-r2-generation-{}",
        svode_runtime::channel::GENERATION
    )
}

async fn connect() -> Result<ChannelClient, ToolError> {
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
    connect_agent_with_context(
        &config,
        Placement::Standalone,
        MCP_VERSION,
        process_context()?,
    )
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

pub(crate) async fn run() -> Result<(), ToolError> {
    let session = Arc::new(
        tokio::time::timeout(SESSION_CONNECT_TIMEOUT, async {
            let client = connect().await?;
            // A refused origin is a typed failure, not a successful empty catalogue.
            let catalogue = client.agent_catalogue().await.map_err(channel_error)?;
            Ok::<_, ToolError>((client, catalogue))
        })
        .await
        .unwrap_or_else(|_| {
            Err(ToolError::new(
                "RUNTIME_UNAVAILABLE",
                "Server Agent connection timed out",
            ))
        }),
    );
    stdio::serve(
        |method, params| {
            let session = session.clone();
            async move {
                match session.as_ref() {
                    Ok((client, catalogue)) => request(client, catalogue, &method, params).await,
                    Err(error) => Err(error.clone()),
                }
            }
        },
        true,
    )
    .await
}

async fn request(
    client: &ChannelClient,
    catalogue: &[AgentTool],
    method: &str,
    params: Value,
) -> Result<IpcResponse, ToolError> {
    let mut response = IpcResponse {
        result: None,
        tool_result: None,
        error: None,
    };
    if client.is_closed() {
        return Err(channel_error(ChannelError::Closed));
    }
    match method {
        "initialize" => response.result = Some(control::initialize_agent(&client.hello().build)),
        "ping" => response.result = Some(json!({"ok": true})),
        "tools/list" => {
            response.result = Some(json!({
                "tools": catalogue.iter().map(|tool| &tool.definition).collect::<Vec<_>>()
            }));
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                response.error = Some(ToolError::new(
                    "INVALID_REQUEST",
                    "tools/call requires name",
                ));
                return Ok(response);
            };
            let Some(tool) = catalogue
                .iter()
                .find(|tool| tool.definition.get("name").and_then(Value::as_str) == Some(name))
            else {
                response.error = Some(ToolError::new(
                    "UNKNOWN_TOOL",
                    format!("unknown Svode MCP tool: {name}"),
                ));
                return Ok(response);
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            // R2's parameters are a map; keep the shared decoder's error
            // semantics when the caller supplied a malformed arguments value.
            let args = svode_tools::dispatch::decode::<Map<String, Value>>(args)?;
            let read_only =
                tool.definition.pointer("/annotations/readOnlyHint") == Some(&Value::Bool(true));
            let result = client
                .call(tool.address.clone(), name, args)
                .await
                .map_err(|error| call_error(error, read_only))?;
            response.tool_result = Some(serde_json::from_value(result).map_err(|_| {
                ToolError::new(
                    "RUNTIME_PROTOCOL_ERROR",
                    "The runtime did not return a tool result",
                )
            })?);
        }
        _ => response.error = Some(ToolError::new("UNKNOWN_METHOD", "unknown Agent method")),
    }
    Ok(response)
}

// After dispatch, a lost terminal reply is not evidence that a mutation
// did not happen. Use the accepting owner's published annotation just for
// the error outcome, never for authority or local dispatch.
fn call_error(error: ChannelError, read_only: bool) -> ToolError {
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

fn channel_error(error: ChannelError) -> ToolError {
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
pub async fn probe() -> svode_connect::BridgeProbe {
    let (reachable, error) = match tokio::time::timeout(PROBE_TIMEOUT, connect()).await {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_business_error_evidence_and_transport_class() {
        let error = channel_error(ChannelError::Operation(RuntimeError::Operation {
            code: "AGENT_CALLER_ORIGIN_UNVERIFIED".into(),
            evidence: json!({"message":"unknown origin","detail":true}),
        }));
        assert_eq!(error.code, "AGENT_CALLER_ORIGIN_UNVERIFIED");
        assert_eq!(error.message, "unknown origin");
        assert_eq!(error.evidence["detail"], true);
        assert_eq!(
            channel_error(ChannelError::Closed).code,
            "RUNTIME_UNAVAILABLE"
        );
        assert_eq!(
            call_error(ChannelError::Closed, true).code,
            "RUNTIME_UNAVAILABLE"
        );
        assert_eq!(
            call_error(ChannelError::Closed, false).code,
            "OPERATION_OUTCOME_UNKNOWN"
        );
        assert_eq!(
            channel_error(ChannelError::Operation(
                RuntimeError::OperationOutcomeUnknown
            ))
            .code,
            "OPERATION_OUTCOME_UNKNOWN"
        );
    }
}
