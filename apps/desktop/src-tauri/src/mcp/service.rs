use std::path::{Path, PathBuf};

use serde_json::Value;
use tauri::AppHandle;

use super::active::ActiveProjectState;
use crate::git::GitState;
use crate::index::IndexState;
use crate::index::update::IndexUpdateState;
use svode_mcp::protocol::IpcContextOverride;
use svode_runtime::mcp::context::{ActiveProjectContext, CallerPaths};
use svode_tools::error::ToolError;
use svode_tools::host::{RequestTarget, RoutineCaller};
use svode_tools::result::ToolCallResult;

mod dispatch;

pub(crate) use dispatch::DesktopMcpHost;
pub use dispatch::call_tool_with_context;

/// Frozen target of a request in the public MCP addressing vocabulary.
fn request_target(
    context: &ActiveProjectContext,
    routine_caller: Option<RoutineCaller>,
) -> RequestTarget {
    RequestTarget {
        project_path: context.project_path.clone(),
        default_space_id: context.active_space_id.clone(),
        default_space_path: context.active_space_path.clone(),
        routine_caller,
    }
}

// Decode addressing only; the caller's Routine provenance remains with Desktop.
fn caller_paths(context: Option<&IpcContextOverride>) -> CallerPaths<'_> {
    context.map_or_else(CallerPaths::default, |context| {
        CallerPaths::from_text(
            context.project_path.as_deref(),
            context.caller_cwd.as_deref(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn public_project_paths_match_the_desktop_active_context() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("Project Пример");
        let child = project.join("Child Space");
        std::fs::create_dir_all(project.join(".svode")).unwrap();
        std::fs::create_dir_all(child.join(".svode")).unwrap();
        std::fs::write(
            project.join(".svode/config.json"),
            r#"{"name":"Project","spaces":[{"id":"child","path":"Child Space","repo":null}]}"#,
        )
        .unwrap();
        std::fs::write(child.join(".svode/config.json"), r#"{"name":"Child"}"#).unwrap();
        let caller = child.canonicalize().unwrap();
        let context = svode_runtime::mcp::context::resolve_context(
            None,
            CallerPaths {
                project_path: Some(&project),
                caller_cwd: Some(&caller),
            },
            || None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(context.active_space_id.as_deref(), Some("child"));
        let target = request_target(&context, None);
        let host = svode_tools::standalone::StandaloneHost::new("test");
        let result = svode_tools::dispatch::call_tool(
            &host,
            Some(&target),
            "get_project_info",
            serde_json::json!({}),
        )
        .await;
        assert!(!result.is_error, "{result:?}");
        let info = result.structured_content.unwrap();
        assert_eq!(info["projectPath"], context.project_path);
        assert_eq!(info["activeSpacePath"], context.active_space_path);
        assert_eq!(info["spaces"][0]["path"], context.project_path);
        assert_eq!(info["spaces"][1]["path"], context.active_space_path);
        let result = svode_tools::dispatch::call_tool(
            &host,
            Some(&target),
            "list_spaces",
            serde_json::json!({}),
        )
        .await;
        assert!(!result.is_error, "{result:?}");
        assert_eq!(result.structured_content.unwrap()["spaces"], info["spaces"]);
    }
}
