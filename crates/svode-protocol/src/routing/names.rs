//! Operation names used in native requests and match patterns.

pub const OPEN_OPERATION: &str = super::operations::local_project_open.name;
pub const OPEN_FOLDER_OPERATION: &str = super::operations::open_project_folder.name;
pub const LOCAL_LAST_VIEW_OPERATION: &str = super::operations::local_last_view.name;
pub const LOCAL_SET_LAST_VIEW_OPERATION: &str = super::operations::local_set_last_view.name;
pub const LOCAL_SELECT_OPERATION: &str = super::operations::local_project_select.name;
pub const LOCAL_RECHECK_OPERATION: &str = super::operations::local_recheck_projects.name;
pub const LOCAL_CONFIG_REPAIR_READ: &str = super::operations::local_config_repair_read.name;
pub const LOCAL_CONFIG_REPAIR_RESOLVE: &str = super::operations::local_config_repair_resolve.name;
pub const LOCAL_NATIVE_PROJECT_PATH: &str = super::operations::local_native_project_path.name;
pub const LIST_OPERATION: &str = super::operations::list_host_projects.name;
/// Full Home projection from one registry snapshot.
pub const LIST_LOCAL_PROJECTS_OPERATION: &str = super::operations::list_projects.name;
/// Passive metadata for one registered copy. Unlike selection this never opens or repairs it.
pub const SNAPSHOT_OPERATION: &str = super::operations::read_host_project_snapshot.name;
pub const SELECT_OPERATION: &str = super::operations::select_host_project.name;
pub const PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT: &str =
    super::operations::publish_local_mcp_active_context.name;
pub const SET_LOCAL_AUTOMATION_HOLD: &str = super::operations::runtime_local_automation_hold.name;
pub const LOCAL_AUTOMATION_CONTEXT: &str = super::operations::runtime_local_automation_context.name;
pub const STATUS_OPERATION: &str = super::operations::runtime_lifecycle_status.name;
pub const STOP_OPERATION: &str = super::operations::runtime_lifecycle_stop.name;
pub const CONFIRM_OWNER_PROFILE: &str = super::operations::confirm_owner_profile.name;
pub const READ_OWNER_PROFILE: &str = super::operations::read_owner_profile.name;
pub const UPDATE_OWNER_PROFILE: &str = super::operations::update_owner_profile.name;

pub mod local_sign_in {
    pub const START: &str = super::super::operations::local_agent_sign_in_start.name;
    pub const WRITE: &str = super::super::operations::local_agent_sign_in_write.name;
    pub const RESIZE: &str = super::super::operations::local_agent_sign_in_resize.name;
    pub const CLOSE: &str = super::super::operations::local_agent_sign_in_close.name;
    pub const PATHS: &str = super::super::operations::local_agent_sign_in_paths.name;
    pub const RESOURCES: &str = super::super::operations::local_agent_sign_in_resources.name;
}
