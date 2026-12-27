//! Runtime owners of hand-written Interface handlers. A binding can
//! publish only the declarations it handles, even if a future route
//! advertises the same capability.
use super::OperationMembership;
use svode_protocol::{
    Capability,
    routing::{Kind, Scope, operations},
};

#[derive(Clone, Copy)]
pub(crate) struct Handlers {
    pub capability: Capability,
    select: fn(&str) -> Option<(Scope, Kind)>,
    #[cfg(test)]
    pub operations: &'static [svode_protocol::routing::OperationRouting],
}

impl Handlers {
    pub const fn membership(self) -> OperationMembership {
        OperationMembership::Interface(self.select)
    }
}

macro_rules! bind {
    ($($group:ident: [$first:ident $(, $method:ident)*];)+) => {
        $(pub(crate) const $group: Handlers = Handlers {
            capability: operations::$first.capability,
            select: |name| {
                const ROUTES: &[svode_protocol::routing::OperationRouting] = &[operations::$first $(, operations::$method)*];
                ROUTES.iter().find(|route| route.name == name && route.supports(operations::$first.capability))
                    .map(|route| (route.scope, route.kind))
            },
            #[cfg(test)]
            operations: &[operations::$first $(, operations::$method)*],
        };)+
        #[cfg(test)]
        pub(crate) const ALL: &[Handlers] = &[$($group),+];
    }
}

bind! {
    OWNER_IDENTITY: [confirm_owner_profile, update_owner_profile, read_owner_profile];
    LOCAL_PROJECT_OPEN: [local_last_view, local_native_project_path, local_config_repair_read, local_set_last_view, local_config_repair_resolve, local_recheck_projects, local_project_open, open_project_folder, local_project_select];
    PROJECT_CATALOGUE: [list_projects, list_host_projects, read_host_project_snapshot];
    PROJECT_SELECTION: [select_host_project, list_host_projects, read_host_project_snapshot];
    LOCAL_MCP_ACTIVE_CONTEXT: [publish_local_mcp_active_context];
    LIFECYCLE: [runtime_lifecycle_status, runtime_lifecycle_stop];
    LOCAL_AUTOMATION_HOLD: [runtime_local_automation_hold, runtime_local_automation_context];
    LOCAL_AGENT_SIGN_IN: [local_agent_sign_in_start, local_agent_sign_in_write, local_agent_sign_in_resize, local_agent_sign_in_close, local_agent_sign_in_paths, local_agent_sign_in_resources];
}
