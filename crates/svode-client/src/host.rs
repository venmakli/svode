//! A missing project address is meaningful only on a host operation.
//! The caller's captured copy session selects that host before dispatch.
use serde_json::{Value, json};
use svode_protocol::{
    Capability, RuntimeError,
    routing::{Kind, OperationRouting, Scope, operations},
};

/// A provisioning ticket belongs to the retained Home connection, even
/// when a different project happens to be selected by the same window.
pub fn provisioning(operation: &str) -> bool {
    operations::lookup(operation).is_some_and(|route| {
        route.capability == Capability::ProjectProvisioning && route.scope == Scope::Host
    })
}

pub fn setting(operation: &str) -> bool {
    operations::lookup(operation).is_some_and(|route| match route.capability {
        Capability::Git => route.scope == Scope::Host,
        Capability::Variables | Capability::DeviceAgents | Capability::Mcp => true,
        Capability::AgentSessions => matches!(
            operation,
            "agent_runtime_check" | "agent_runtime_last_declarations"
        ),
        _ => false,
    })
}

pub fn external_params(
    route: OperationRouting,
    mut params: Value,
    root: impl FnOnce() -> String,
) -> Result<Value, RuntimeError> {
    match route.name {
        // OS-local Git identity is distinct from the participant profile.
        "get_git_identity" | "set_git_identity" => Err(RuntimeError::CapabilityUnavailable),
        _ => {
            if route.capability == Capability::Mcp {
                params["projectPath"] = json!(root());
            }
            Ok(params)
        }
    }
}

/// Status can reconcile previously connected clients. Like a read, it may
/// join a verified running host when Home has no retained connection.
pub fn permit_join(route: OperationRouting) -> Result<(), RuntimeError> {
    if route.kind == Kind::Read || route.name == operations::mcp_get_status.name {
        Ok(())
    } else {
        Err(RuntimeError::RuntimeUnavailable)
    }
}

pub fn direct(route: OperationRouting, host: bool) -> Result<OperationRouting, RuntimeError> {
    (host
        && matches!(route.scope, Scope::Host | Scope::HostOrProject)
        && route.kind != Kind::Subscription
        && (route.channel_fields == Some(&[])
            || (matches!(route.capability, Capability::Variables | Capability::Mcp)
                && route.scope == Scope::HostOrProject
                && route.channel_fields.is_some()))
        && route.relative_fields.is_empty()
        && !route.channel_stream)
        .then_some(route)
        .ok_or(RuntimeError::AddressDenied)
}

pub fn installation_params(
    route: OperationRouting,
    params: Value,
) -> Result<serde_json::Map<String, Value>, RuntimeError> {
    let Value::Object(mut params) = params else {
        return Err(RuntimeError::AddressDenied);
    };
    if route.capability == Capability::Mcp && params.get("projectPath").is_some_and(Value::is_null)
    {
        params.remove("projectPath");
    }
    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_do_not_acquire_another_owners_authority() {
        for route in [
            operations::set_git_identity,
            operations::agent_default_set,
            operations::upsert_app_variable,
            operations::mcp_install_client,
        ] {
            assert!(setting(route.name));
            assert!(matches!(
                permit_join(route),
                Err(RuntimeError::RuntimeUnavailable)
            ));
        }
        assert!(permit_join(operations::mcp_get_status).is_ok());
        assert!(permit_join(operations::get_git_identity).is_ok());
        assert!(matches!(
            external_params(operations::get_git_identity, json!({}), || panic!()),
            Err(RuntimeError::CapabilityUnavailable)
        ));
        assert!(matches!(
            direct(operations::mcp_get_status, false),
            Err(RuntimeError::AddressDenied)
        ));
        assert!(matches!(
            direct(operations::agent_runtime_release_draft, true),
            Err(RuntimeError::AddressDenied)
        ));
        assert!(!setting(operations::git_credential_plan_clone.name));
        assert!(!setting(operations::agent_runtime_release_draft.name));
        assert_eq!(
            external_params(operations::mcp_get_status, json!({}), || "selected".into()).unwrap(),
            json!({"projectPath":"selected"})
        );
        assert!(
            installation_params(operations::mcp_get_status, json!({"projectPath":null}))
                .unwrap()
                .is_empty()
        );
    }
}
