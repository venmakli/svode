//! Stdio adapter for the existing native R2 Agent channel. The accepting
//! owner issues the catalogue and addresses; this process forwards the
//! launch's context once and never reconnects or falls back to another runtime.
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_runtime::{
    RuntimeError,
    channel::{AgentTool, ChannelClient, ChannelError},
    framing::FrameError,
    mcp::agent::{channel_error, connect},
};
use svode_tools::error::ToolError;

use crate::{MCP_VERSION, control, protocol::IpcResponse, stdio};

const SESSION_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn run() -> Result<(), ToolError> {
    let session = Arc::new(
        tokio::time::timeout(SESSION_CONNECT_TIMEOUT, async {
            let client = connect(MCP_VERSION).await?;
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
