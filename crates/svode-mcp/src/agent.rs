//! Stdio adapter for the existing native R2 Agent channel. The accepting
//! owner issues the catalogue and addresses; this process forwards the
//! frozen launch context and reconnects only external, tokenless callers.
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_protocol::AgentTool;
use svode_runtime::{
    channel::{ChannelClient, ChannelError},
    mcp::agent::{AgentLaunch, call_error, channel_error, installation_changing},
};
use svode_tools::error::ToolError;

use crate::{MCP_VERSION, control, protocol::IpcResponse, stdio};

const SESSION_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

async fn open(launch: &AgentLaunch) -> Result<(ChannelClient, Vec<AgentTool>), ToolError> {
    tokio::time::timeout(SESSION_CONNECT_TIMEOUT, async {
        loop {
            while !launch.managed() && installation_changing() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let result = async {
                let client = launch.connect(MCP_VERSION).await?;
                let tools = client.agent_catalogue().await.map_err(channel_error)?;
                Ok::<_, ToolError>((client, tools))
            }
            .await;
            match result {
                Err(error)
                    if !launch.managed()
                        && (error.code == "INSTALL_UPDATE_IN_PROGRESS"
                            || (error.code == "RUNTIME_UNAVAILABLE"
                                && installation_changing())) =>
                {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                result => return result,
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        Err(ToolError::new(
            "RUNTIME_UNAVAILABLE",
            "Server Agent connection timed out",
        ))
    })
}

fn same_definitions(previous: &[AgentTool], current: &[AgentTool]) -> bool {
    previous.len() == current.len()
        && previous
            .iter()
            .all(|old| current.iter().any(|new| old.definition == new.definition))
}

pub(crate) async fn run() -> Result<(), ToolError> {
    let launch = AgentLaunch::capture();
    let mut session = match &launch {
        Ok(launch) => open(launch).await,
        Err(error) => Err(error.clone()),
    };
    let mut first = true;
    stdio::serve_with_changes(
        async |method, params, changed: &mut bool| {
            let launch = launch.as_ref().map_err(Clone::clone)?;
            let previous_request = !std::mem::take(&mut first);
            if !launch.managed()
                && (session.as_ref().is_ok_and(|(client, _)| client.is_closed())
                    || (session.is_err() && previous_request))
            {
                // Keep the last published definitions through failed attempts.
                let next = open(launch).await?;
                if let Ok((_, old)) = &session {
                    *changed = !same_definitions(old, &next.1);
                }
                session = Ok(next);
            }
            let (client, catalogue) = session.as_ref().map_err(Clone::clone)?;
            request(client, catalogue, &method, params, !launch.managed()).await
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
    reconnectable: bool,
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
        "initialize" => {
            response.result = Some(control::initialize_agent(
                &client.hello().build,
                reconnectable,
            ))
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use svode_protocol::RuntimeError;

    #[test]
    fn only_definition_changes_invalidate_the_list() {
        let tool = |name: &str, description: &str| AgentTool {
            definition: json!({"name":name,"description":description}),
            address: svode_protocol::RequestAddress::Host,
        };
        let old = [tool("a", "first"), tool("b", "second")];
        assert!(same_definitions(
            &old,
            &[tool("b", "second"), tool("a", "first")]
        ));
        assert!(!same_definitions(
            &old,
            &[tool("a", "changed"), tool("b", "second")]
        ));
        assert!(!same_definitions(&old, &[tool("a", "first")]));
    }

    #[test]
    fn incompatible_handshake_instructs_the_caller_to_restart() {
        use svode_protocol::{Generations, Rejection};
        let error = channel_error(ChannelError::Rejected(Rejection::IncompatibleGenerations {
            client: Generations { min: 1, max: 1 },
            runtime: Generations { min: 2, max: 2 },
        }));
        assert_eq!(error.code, "INCOMPATIBLE_RUNTIME");
        assert!(error.message.contains("Restart the agent session"));
    }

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
