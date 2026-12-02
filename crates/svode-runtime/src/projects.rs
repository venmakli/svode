use serde::{Deserialize, Serialize};
use svode_core::index::resolver::SpaceStatus;
use svode_core::space_config::{SpaceConfig, Unreadable};
use svode_core::storage::lfs::LfsState;

use crate::{Address, error::AppError, registry::operations};

/// The window either serves the project now, or the project has another
/// window, which came forward and took the action.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum EnterProjectResult {
    Opened {
        config: Box<SpaceConfig>,
        project: Box<SpaceInfo>,
    },
    OtherWindow,
}

/// What the window of a project does for an action started in another window:
/// the window comes forward and, for an object, a new chat or Search, opens it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ProjectWindowRequest<T> {
    Focus,
    NewChat,
    Open { item: Box<T> },
    Search,
}

// --- Frontend view type ---

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceInfo {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub description: String,
    pub path: String,
    /// The registered child folder relative to its project. Omitted for root projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_address: Option<String>,
    pub has_spaces: bool,
    #[serde(default)]
    pub has_schema: bool,
    #[serde(default)]
    pub has_app: bool,
    pub last_opened: Option<String>,
    pub status: SpaceStatus,
    #[serde(default)]
    pub lfs_state: LfsState,
    /// Why the project or space config exists but cannot be read; it is then
    /// shown under its folder name, without its spaces and settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_unreadable: Option<Unreadable>,
}

/// What a local path names, for a link to it in the chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PathKind {
    File,
    Directory,
}

/// What is at a local path: a link to it opens it, a drop into the composer
/// attaches it only when it can be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalPath {
    pub kind: PathKind,
    /// A file opens for reading, a folder lists its entries.
    pub readable: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloneProgress {
    pub space_path: String,
    pub phase: String,
    pub percent: u32,
}

operations! {
    capability Projects;
    trait ProjectOperations {
        ListProjects => list_projects()
          -> Vec<SpaceInfo>, AppError; Host, Read; |_p| Address::Host;
        CreateProject => create_project(name: String, icon: String, description: Option<String>, path: String)
          -> SpaceInfo, AppError; Host, Create; |_p| Address::Host;
        OpenProjectFolder => open_project_folder(path: String)
          -> SpaceInfo, AppError; Host, Create; |_p| Address::Host;
        OpenProject => open_project(id: String)
          -> EnterProjectResult, AppError; Host, Change; |_p| Address::Host;
        ActivateHomeProject => activate_home_project(id: String, request: ProjectWindowRequest<serde_json::Value>)
          -> EnterProjectResult, AppError; Host, Change; |_p| Address::Host;
        ProjectClone => project_clone(url: String, target_path: String)
          -> SpaceInfo, AppError; Host, Create; |_p| Address::Host;
        ProjectTargetExists => project_target_exists(path: String)
          -> bool, AppError; Host, Read; |_p| Address::Host;
    }
}
