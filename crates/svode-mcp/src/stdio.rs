use serde_json::{Value, json};
use svode_tools::error::ToolError;
use svode_tools::result::ToolCallResult;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::protocol::IpcResponse;

/// Serves one MCP stdio session until stdin ends or the process receives
/// SIGINT/SIGTERM. A request in flight completes first; nothing runs after
/// the loop ends.
pub(crate) async fn serve<Request, Future>(
    request: Request,
    typed_errors: bool,
) -> Result<(), ToolError>
where
    Request: Fn(String, Value) -> Future,
    Future: std::future::Future<Output = Result<IpcResponse, ToolError>>,
{
    serve_with_changes(
        async |method, params, _| request(method, params).await,
        typed_errors,
    )
    .await
}

pub(crate) async fn serve_with_changes(
    mut request: impl AsyncFnMut(String, Value, &mut bool) -> Result<IpcResponse, ToolError>,
    typed_errors: bool,
) -> Result<(), ToolError> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        let line = tokio::select! {
            line = lines.next_line() => line?,
            () = &mut shutdown => break,
        };
        let Some(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let mut changed = false;
        let dispatch = async |method, params| request(method, params, &mut changed).await;
        if let Some(response) =
            Box::pin(handle_jsonrpc_line_with(&line, dispatch, typed_errors)).await
        {
            if changed {
                stdout
                    .write_all(
                        b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n",
                    )
                    .await?;
            }
            let mut bytes = serde_json::to_vec(&response)?;
            bytes.push(b'\n');
            stdout.write_all(&bytes).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

/// Resolves on the first SIGINT or SIGTERM; a signal received while a
/// request runs is kept until the loop polls again.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut interrupt), Ok(mut terminate)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn handle_jsonrpc_line_with(
    line: &str,
    mut desktop_request: impl AsyncFnMut(String, Value) -> Result<IpcResponse, ToolError>,
    typed_errors: bool,
) -> Option<Value> {
    let request: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => {
            return Some(error_response(json!(null), -32700, &error.to_string()));
        }
    };
    let id = request.get("id").cloned();
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    if id.is_none() && method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap_or(json!(null));
    match method {
        "initialize" | "ping" | "tools/list" | "tools/call" => {
            let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
            Some(forward_desktop_response(
                id,
                method,
                desktop_request(method.to_string(), params).await,
                typed_errors,
            ))
        }
        _ => Some(error_response(id, -32601, "method not found")),
    }
}

fn forward_desktop_response(
    id: Value,
    method: &str,
    response: Result<IpcResponse, ToolError>,
    typed_errors: bool,
) -> Value {
    let response = match response {
        Ok(response) => response,
        Err(error) if method == "tools/call" => {
            return ok_tool_response(id, ToolCallResult::business_error(error));
        }
        Err(error) => return tool_error_response(id, -32603, error, typed_errors),
    };

    if let Some(error) = response.error {
        if matches!(error.code.as_str(), "INVALID_REQUEST" | "UNKNOWN_TOOL") {
            return tool_error_response(id, -32602, error, typed_errors);
        }
        if error.code == "UNKNOWN_METHOD" {
            return tool_error_response(id, -32601, error, typed_errors);
        }
        if method == "tools/call" {
            return ok_tool_response(id, ToolCallResult::business_error(error));
        }
        return tool_error_response(id, -32603, error, typed_errors);
    }

    if method == "tools/call" {
        return match response.tool_result {
            Some(result) => ok_tool_response(id, result),
            None => ok_tool_response(
                id,
                ToolCallResult::business_error(ToolError::new(
                    "RUNTIME_PROTOCOL_ERROR",
                    "runtime did not return a tool result",
                )),
            ),
        };
    }

    ok_response(id, response.result.unwrap_or_else(|| json!({})))
}

fn ok_tool_response(id: Value, result: ToolCallResult) -> Value {
    ok_response(
        id,
        serde_json::to_value(result).unwrap_or_else(|_| json!({})),
    )
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn tool_error_response(id: Value, code: i64, error: ToolError, typed_errors: bool) -> Value {
    let mut response = error_response(id, code, &error.message);
    if typed_errors {
        response["error"]["data"] = json!(error);
    }
    response
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[tokio::test]
    async fn initialize_and_catalog_are_forwarded_from_active_desktop() {
        let response = handle_jsonrpc_line_with(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            |method, _| async move {
                assert_eq!(method, "initialize");
                Ok(IpcResponse {
                    result: Some(json!({
                        "protocolVersion": "desktop-protocol",
                        "serverInfo": { "name": "svode", "version": "desktop-build" },
                        "capabilities": { "tools": {} },
                        "instructions": "desktop-owned",
                    })),
                    tool_result: None,
                    error: None,
                })
            },
            false,
        )
        .await
        .expect("response");
        let result = response.get("result").expect("result");
        assert_eq!(result["protocolVersion"], "desktop-protocol");
        assert_eq!(result["serverInfo"]["version"], "desktop-build");
        assert_eq!(result["instructions"], "desktop-owned");

        let response = handle_jsonrpc_line_with(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"cursor":"abc"}}"#,
            |method, params: Value| async move {
                assert_eq!(method, "tools/list");
                assert_eq!(params["cursor"], "abc");
                Ok(IpcResponse {
                    result: Some(json!({ "tools": [{ "name": "desktop_only_tool" }] })),
                    tool_result: None,
                    error: None,
                })
            },
            false,
        )
        .await
        .expect("response");
        let tools = response["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools, &[json!({ "name": "desktop_only_tool" })]);
    }

    #[tokio::test]
    async fn stale_tool_is_rejected_by_active_desktop_without_side_effects() {
        let response = handle_jsonrpc_line_with(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"legacy_tool","arguments":{}}}"#,
            |method, params: Value| async move {
                assert_eq!(method, "tools/call");
                assert_eq!(params["name"], "legacy_tool");
                Ok(IpcResponse {
                    result: None,
                    tool_result: None,
                    error: Some(ToolError::new(
                        "UNKNOWN_TOOL",
                        "unknown Svode MCP tool: legacy_tool",
                    )),
                })
            },
            false,
        )
        .await
        .expect("response");
        assert_eq!(response["error"]["code"], -32602);
        assert!(
            response["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("legacy_tool"))
        );
    }

    #[tokio::test]
    async fn one_bridge_connection_reads_each_catalog_from_current_desktop_owner() {
        let active_catalog = Arc::new(Mutex::new("installed_tool"));
        let request = |method: String, _params: Value| {
            let active_catalog = Arc::clone(&active_catalog);
            async move {
                assert_eq!(method, "tools/list");
                let name = *active_catalog.lock().expect("catalog mutex");
                Ok(IpcResponse {
                    result: Some(json!({ "tools": [{ "name": name }] })),
                    tool_result: None,
                    error: None,
                })
            }
        };

        let first = handle_jsonrpc_line_with(
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/list"}"#,
            &request,
            false,
        )
        .await
        .expect("first response");
        assert_eq!(first["result"]["tools"][0]["name"], "installed_tool");

        *active_catalog.lock().expect("catalog mutex") = "dev_tool";
        let second = handle_jsonrpc_line_with(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#,
            &request,
            false,
        )
        .await
        .expect("second response");
        assert_eq!(second["result"]["tools"][0]["name"], "dev_tool");
    }

    #[tokio::test]
    async fn unknown_method_is_protocol_error() {
        let response = handle_jsonrpc_line_with(
            r#"{"jsonrpc":"2.0","id":5,"method":"resources/list"}"#,
            |_, _| async { unreachable!("unknown methods stay in the transport adapter") },
            false,
        )
        .await
        .expect("response");
        assert_eq!(response["error"]["code"], -32601);
    }
}
