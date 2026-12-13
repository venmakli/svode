//! Execution of catalog tools against a host.

pub use crate::tools::mark_project_result_bound;

use std::{future::Future, pin::Pin};

use serde::Deserialize;
use serde_json::Value;

use crate::catalog::{self, ToolDefinition};
use crate::error::ToolError;
use crate::host::{RequestTarget, ToolHost};
use crate::result::ToolCallResult;
use crate::tools::{
    agent_actors, app_process, apps, collections, content, creation, import, pages, project,
    routines, search, structure,
};

/// Whether the host serves a catalog tool: it declares the tool and has the
/// capability the tool needs.
fn serves(host: &impl ToolHost, name: &str) -> bool {
    host.serves_tool(name)
        && match name {
            "run_routine" => host.routine_runner().is_some(),
            "get_app_status" | "control_app" => host.app_process().is_some(),
            "create_space" | "create_project" => host.git_host().is_some(),
            _ => true,
        }
}

/// Catalog limited to the tools the host declares.
pub fn served_definitions(host: &impl ToolHost) -> Vec<ToolDefinition> {
    catalog::definitions()
        .into_iter()
        .filter(|definition| serves(host, definition.name))
        .collect()
}

/// Rejects a tool outside the host catalog before any effect. Stale tools of
/// an already open connection end here.
pub fn check_tool(host: &impl ToolHost, name: &str) -> Result<(), ToolError> {
    if catalog::is_mutating_tool(name).is_some() && serves(host, name) {
        return Ok(());
    }
    Err(ToolError::new(
        "UNKNOWN_TOOL",
        format!("unknown Svode MCP tool: {name}"),
    ))
}

/// Whether a tool addresses a Project. A Project-free tool runs without a
/// request target: guidance, App manifest validation and creating a
/// Project.
pub fn requires_project(name: &str) -> bool {
    !matches!(
        name,
        "get_svode_guide" | "validate_app_manifest" | "create_project"
    )
}

/// Executes one tool within a request target frozen by the host. `None`
/// means the host has no open project for this request.
pub async fn call_tool(
    host: &impl ToolHost,
    target: Option<&RequestTarget>,
    name: &str,
    args: Value,
) -> ToolCallResult {
    match call(host, target, name, args).await {
        Ok(result) => result,
        Err(error) => ToolCallResult::business_error(error),
    }
}

/// Allocate only the selected large operation, outside the dispatcher's poll
/// frame. Boxing an already constructed future in a match arm can still reserve
/// all the inactive arms' construction temporaries in that frame.
#[inline(never)]
fn selected<F: Future>(create: impl FnOnce() -> F) -> Pin<Box<F>> {
    Box::pin(create())
}

async fn call(
    host: &impl ToolHost,
    target: Option<&RequestTarget>,
    name: &str,
    args: Value,
) -> Result<ToolCallResult, ToolError> {
    check_tool(host, name)?;
    match name {
        "get_svode_guide" => project::get_svode_guide(),
        "validate_app_manifest" => apps::validate_app_manifest(decode(args)?),
        "list_apps" => {
            let args = decode(args)?;
            apps::list_apps(require(target)?, args)
        }
        "get_app" => {
            let args = decode(args)?;
            apps::get_app(require(target)?, args)
        }
        "get_project_info" => project::get_project_info(host, require(target)?).await,
        "list_spaces" => project::list_spaces(host, require(target)?).await,
        "list_pages" => {
            let args = decode(args)?;
            content::list_pages(require(target)?, args)
        }
        "list_collections" => {
            let args = decode(args)?;
            content::list_collections(require(target)?, args)
        }
        "read_page" => {
            let args = decode(args)?;
            content::read_page(host, require(target)?, args).await
        }
        "read_space_readme" => {
            let args = decode(args)?;
            content::read_space_readme(host, require(target)?, args).await
        }
        "read_collection_readme" => {
            let args = decode(args)?;
            content::read_collection_readme(host, require(target)?, args).await
        }
        "read_collection_item" => {
            let args = decode(args)?;
            content::read_collection_item(host, require(target)?, args).await
        }
        "write_page" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| pages::write_page(host, target, args)).await
        }
        "create_page" => {
            let args = decode(args)?;
            pages::create_page(host, require(target)?, args).await
        }
        "update_page_metadata" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| pages::update_page_metadata(host, target, args)).await
        }
        "write_space_readme" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| pages::write_space_readme(host, target, args)).await
        }
        "update_space_metadata" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| pages::update_space_metadata(host, target, args)).await
        }
        "write_collection_readme" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| pages::write_collection_readme(host, target, args)).await
        }
        "update_collection_metadata" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| pages::update_collection_metadata(host, target, args)).await
        }
        "update_collection_item_fields" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| pages::update_collection_item_fields(host, target, args)).await
        }
        "update_collection_item_body" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| pages::update_collection_item_body(host, target, args)).await
        }
        "update_collection_item_metadata" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| pages::update_collection_item_metadata(host, target, args)).await
        }
        "get_git_status" => {
            let args = decode(args)?;
            project::get_git_status(host, require(target)?, args).await
        }
        "get_collection_schema" => {
            let args = decode(args)?;
            collections::get_collection_schema(require(target)?, args)
        }
        "list_collection_templates" => {
            let args = decode(args)?;
            collections::list_collection_templates(require(target)?, args)
        }
        "create_collection_template" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| collections::create_collection_template(host, target, args)).await
        }
        "query_collection_items" => {
            let args = decode(args)?;
            collections::query_collection_items(host, require(target)?, args).await
        }
        "list_actors" => {
            let args = decode(args)?;
            collections::list_actors(host, require(target)?, args).await
        }
        "list_agent_actors" => {
            let args = decode(args)?;
            agent_actors::list_agent_actors(require(target)?, args)
        }
        "validate_collection_integrity" => {
            let args = decode(args)?;
            collections::validate_collection_integrity(require(target)?, args)
        }
        "add_collection_column" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| collections::add_collection_column(host, target, args)).await
        }
        "update_collection_column" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| collections::update_collection_column(host, target, args)).await
        }
        "delete_collection_column" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| collections::delete_collection_column(host, target, args)).await
        }
        "add_collection_view" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| collections::add_collection_view(host, target, args)).await
        }
        "update_collection_view" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| collections::update_collection_view(host, target, args)).await
        }
        "delete_collection_view" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| collections::delete_collection_view(host, target, args)).await
        }
        "search_pages" => {
            let args = decode(args)?;
            search::search_pages(host, require(target)?, args).await
        }
        "search_knowledge" => {
            let args = decode(args)?;
            search::search_knowledge(host, require(target)?, args).await
        }
        "get_knowledge_node" => {
            let args = decode(args)?;
            search::get_knowledge_node(host, require(target)?, args).await
        }
        "get_knowledge_neighbors" => {
            let args = decode(args)?;
            search::get_knowledge_neighbors(host, require(target)?, args).await
        }
        "get_related_context" => {
            let args = decode(args)?;
            search::get_related_context(host, require(target)?, args).await
        }
        "get_knowledge_status" => {
            let args = decode(args)?;
            search::get_knowledge_status(host, require(target)?, args).await
        }
        "create_collection" => {
            let args = decode(args)?;
            structure::create_collection(host, require(target)?, args).await
        }
        "convert_to_collection" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| structure::convert_to_collection(host, target, args)).await
        }
        "convert_page_to_leaf" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| structure::convert_page_to_leaf(host, target, args)).await
        }
        "delete_page" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| structure::delete_page(host, target, args)).await
        }
        "delete_collection_item" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| structure::delete_collection_item(host, target, args)).await
        }
        "delete_collection" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| structure::delete_collection(host, target, args)).await
        }
        "rename_content" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| structure::rename_content(host, target, args)).await
        }
        "move_content" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| structure::move_content(host, target, args)).await
        }
        "reorder_content" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| structure::reorder_content(host, target, args)).await
        }
        "create_space" | "create_project" => {
            creation_call(
                host,
                target,
                name,
                args,
                |request| host.create_project(request),
                |request| host.create_space(request),
            )
            .await
        }
        "reorder_spaces" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| structure::reorder_spaces(host, target, args)).await
        }
        "import_asset" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| import::import_asset(host, target, args)).await
        }
        "list_routines" => {
            let args = decode(args)?;
            routines::list_routines(host, require(target)?, args).await
        }
        "get_routine" => {
            let args = decode(args)?;
            routines::get_routine(host, require(target)?, args).await
        }
        "create_routine" => {
            let args = decode(args)?;
            routines::create_routine(host, require(target)?, args).await
        }
        "update_routine" => {
            let args = decode(args)?;
            routines::update_routine(host, require(target)?, args).await
        }
        "delete_routine" => {
            let args = decode(args)?;
            routines::delete_routine(host, require(target)?, args).await
        }
        "run_routine" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| routines::run_routine(host, target, args)).await
        }
        "get_app_status" => {
            let args = decode(args)?;
            app_process::get_app_status(host, require(target)?, args).await
        }
        "control_app" => {
            let args = decode(args)?;
            app_process::control_app(host, require(target)?, args).await
        }
        _ => Err(ToolError::new(
            "UNKNOWN_TOOL",
            format!("unknown Svode MCP tool: {name}"),
        )),
    }
}

/// The short elected owner supplies only the two protected creators.
/// Argument validation, business results and session binding stay shared.
pub async fn creation_call<P, S>(
    host: &impl ToolHost,
    target: Option<&RequestTarget>,
    name: &str,
    args: Value,
    project: impl FnOnce(svode_core::project::root::ProjectCreate) -> P,
    space: impl FnOnce(svode_core::project::space::SpaceCreate) -> S,
) -> Result<ToolCallResult, ToolError>
where
    P: Future<Output = Result<svode_core::project::root::ProjectCreated, ToolError>> + Send,
    S: Future<Output = Result<svode_core::project::space::SpaceCreated, ToolError>> + Send,
{
    match name {
        "create_space" => {
            let args = decode(args)?;
            let target = require(target)?;
            selected(|| creation::create_space(host, target, args, space)).await
        }
        "create_project" => {
            let args = decode(args)?;
            selected(|| creation::create_project(host, target, args, project)).await
        }
        _ => Err(ToolError::new("UNKNOWN_TOOL", "Expected a topology tool")),
    }
}

fn require(target: Option<&RequestTarget>) -> Result<&RequestTarget, ToolError> {
    target.ok_or_else(ToolError::no_active_project)
}

pub fn decode<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, ToolError> {
    serde_json::from_value(value).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standalone::StandaloneHost;

    #[test]
    fn shared_dispatch_future_stays_bounded_for_every_tool() {
        let host = StandaloneHost::new("test");
        let future = call_tool(&host, None, "get_svode_guide", Value::Null);
        let size = std::mem::size_of_val(&future);
        assert!(size <= 16 * 1024, "tool dispatch future size: {size} bytes");
    }
}
