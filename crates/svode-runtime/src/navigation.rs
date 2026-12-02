pub mod host;
pub mod state;
use serde::{Deserialize, Serialize};
use svode_core::routines::model::RoutineOwnerKind;

use crate::{Address, error::AppError, registry::operations};

operations! {
    capability Navigation;
    trait NavigationOperations {
        Read => navigation_read(project_path: String)
            -> NavigationState, AppError; Project, Read; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Pin => navigation_pin(project_path: String, item: NavigationItem)
            -> NavigationState, AppError; Project, Change; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Keep => navigation_keep(project_path: String, item: NavigationItem, before: Option<NavigationKey>)
            -> NavigationState, AppError; Project, Change; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Unpin => navigation_unpin(project_path: String, keys: Vec<NavigationKey>)
            -> NavigationState, AppError; Project, Change; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Unkeep => navigation_unkeep(project_path: String, keys: Vec<NavigationKey>)
            -> NavigationState, AppError; Project, Change; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Forget => navigation_forget(project_path: String, keys: Vec<NavigationKey>)
            -> NavigationState, AppError; Project, Change; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Retitle => navigation_retitle(project_path: String, item: NavigationItem)
            -> NavigationState, AppError; Project, Change; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Describe => navigation_describe(project_path: String, item: NavigationItem)
            -> Option<ResolvedItem>, AppError; Project, Read; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
    }
}

/// Typed identity of an object in the navigation state. Artifacts are keyed
/// by their registered Space (`None` for the Project root) and normalized
/// repo-relative path; a session by its canonical id, or by its launch id
/// until the catalog knows the canonical one. An item of a fixed Collection
/// is keyed by its identity at the owner of its domain, in the Space whose
/// Collection shows it: a Routine by its owner and the id of its definition,
/// an Agent Actor by its id, a person by the canonical email in the
/// repository of the Space, an item of the "Context" by the stable id the
/// scanner gives it in the Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NavigationKey {
    #[serde(rename_all = "camelCase")]
    Space {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Page {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        path: String,
    },
    #[serde(rename_all = "camelCase")]
    Collection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        path: String,
    },
    #[serde(rename_all = "camelCase")]
    Attachment {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        path: String,
    },
    #[serde(rename_all = "camelCase")]
    App {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        path: String,
    },
    #[serde(rename_all = "camelCase")]
    Session {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    SessionLaunch {
        launch_id: String,
    },
    Routine(NavigationRoutine),
    #[serde(rename_all = "camelCase")]
    AgentActor {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        actor_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Person {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        email: String,
    },
    #[serde(rename_all = "camelCase")]
    ContextItem {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_id: Option<String>,
        item_id: String,
    },
}

/// A navigation entry with the display snapshot shown while its source is
/// unavailable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigationItem {
    pub key: NavigationKey,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// The Routine whose launch kept this session in Now (DF-210 R3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine: Option<NavigationRoutine>,
}

/// A Routine by its owner and id, as a kept session remembers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigationRoutine {
    /// The registered Space of the owner; none for the Project root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    pub owner_kind: RoutineOwnerKind,
    pub owner_path: String,
    pub routine_id: String,
}

/// A pinned or kept item as the frontend sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedItem {
    #[serde(flatten)]
    pub item: NavigationItem,
    /// Whether the source read shows the target; `None` for sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available: Option<bool>,
    /// The path an available artifact opens by: the Page file or README of
    /// a folder owner as the tree shows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_path: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigationState {
    /// In pin order, newest last.
    pub pinned: Vec<ResolvedItem>,
    /// Kept in Now, in keep order, newest last.
    pub kept: Vec<ResolvedItem>,
}
