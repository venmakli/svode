mod agent_actor_host;
pub mod agent_catalog;
pub mod host;
mod mutations;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use svode_core::actors::resolver::{ActorActivity, ActorCandidate, ActorCatalog};
use svode_core::agent_actors::local::ActorMode;
use svode_core::agent_actors::{AgentActor, AgentActorCatalogDiagnostic};
use svode_core::git::autocommit::ExactPathPersistenceOutcome;

use crate::device_agents::AgentLabel;
use crate::{Address, error::AppError, registry::operations};

macro_rules! actor_space {
    ($args:ident) => {
        Address::SpaceConfig {
            space: &$args.space_path,
            project: None,
        }
    };
    ($args:ident, $field:ident) => {
        Address::SpaceConfig {
            space: &$args.$field,
            project: Some(&$args.project_path),
        }
    };
}

operations! {
    capability Actors;
    trait ActorOperations {
        GetCatalog => actors_get_catalog(space_path: String)
            -> ActorCatalog, AppError; Space, Read; |p| actor_space!(p);
            @channel ["spacePath" => space_path];
        RefreshCatalog => actors_refresh_catalog(space_path: String)
            -> ActorCatalog, AppError; Space, Read; |p| actor_space!(p);
            @channel ["spacePath" => space_path];
        GetActivity => actors_get_activity(space_path: String, canonical_email: String,
            selected_year: Option<i32>, selected_day: Option<String>, cursor: Option<String>)
            -> ActorActivity, AppError; Space, Read; |p| actor_space!(p);
            @channel ["spacePath" => space_path];
        PreviewMutation => actors_preview_mutation(project_path: String, space_path: String,
            action: ActorMutationAction)
            -> ActorMutationPreviewResult, AppError; Space, Read; |p| actor_space!(p, space_path);
            @channel ["projectPath" => project_path, "spacePath" => space_path];
        ApplyMutation => actors_apply_mutation(project_path: String, space_path: String,
            review: ActorMutationReview)
            -> ActorMutationApplyResult, AppError; Space, Change; |p| actor_space!(p, space_path);
            @channel ["projectPath" => project_path, "spacePath" => space_path];
        GetMailmapSaveReview => actors_get_mailmap_save_review(project_path: String, space_path: String)
            -> ActorMailmapSaveReviewResult, AppError; Space, Read; |p| actor_space!(p, space_path);
            @channel ["projectPath" => project_path, "spacePath" => space_path];
        SaveMailmap => actors_save_mailmap(project_path: String, space_path: String,
            review: ActorMailmapSaveReview)
            -> ActorMailmapSaveResult, AppError; Space, Change; |p| actor_space!(p, space_path);
            @channel ["projectPath" => project_path, "spacePath" => space_path];
    }
    trait ActorCandidateOperations {
        ListActors => list_actors(space_path: String, all_time: Option<bool>)
            -> Vec<ActorCandidate>, AppError; Space, Read; |p| actor_space!(p);
            @channel ["spacePath" => space_path];
        RefreshActors => refresh_actors(space_path: String)
            -> Vec<ActorCandidate>, AppError; Space, Read; |p| actor_space!(p);
            @channel ["spacePath" => space_path];
    }
    trait AgentActorOperations {
        GetAgentActors => agent_actors_get(project_path: Option<String>, space_path: String, standalone: Option<bool>)
            -> AgentActorsReadResult, AppError; Space, Read;
            |p| Address::SpaceConfig {
                space: &p.space_path,
                project: p.project_path.as_deref().filter(|_| !p.standalone.unwrap_or(false)),
            };
            @channel ["projectPath" => project_path, "spacePath" => space_path];
        GenerateId => agent_actors_generate_id() -> String, AppError; Host, Read; |_p| Address::Host; @channel [];
        PreviewDeleteReferences => agent_actors_preview_delete_references(project_path: String,
            owner_path: String, actor_id: String)
            -> AgentActorDeleteReferencePreview, AppError; Space, Read; |p| actor_space!(p, owner_path);
            @channel ["projectPath" => project_path, "ownerPath" => space_path];
        GetAgentActorSaveReview => agent_actors_get_catalog_save_review(project_path: String, owner_path: String)
            -> AgentActorCatalogSaveReviewResult, AppError; Space, Read; |p| actor_space!(p, owner_path);
            @channel ["projectPath" => project_path, "ownerPath" => space_path];
        SaveAgentActors => agent_actors_save_catalog(project_path: String, owner_path: String, review: AgentActorCatalogSaveReview)
            -> AgentActorCatalogSaveResult, AppError; Space, Change; |p| actor_space!(p, owner_path);
            @channel ["projectPath" => project_path, "ownerPath" => space_path];
        MutateAgentActors => agent_actors_mutate(project_path: String, owner_path: String,
            expected_version: Option<String>, mutation: AgentActorMutationInput)
            -> AgentActorMutationResult, AppError; Space, Change; |p| actor_space!(p, owner_path);
            @channel ["projectPath" => project_path, "ownerPath" => space_path];
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ActorMutationAction {
    Add {
        display_name: String,
        canonical_email: String,
    },
    Merge {
        source_canonical_email: String,
        target_canonical_email: String,
    },
    Edit {
        source_canonical_email: String,
        display_name: String,
        canonical_email: String,
    },
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActorMutationBlockReason {
    AccessChecking,
    AccessReadOnly,
    AccessUnknown,
    InvalidMailmap,
    UnsafeMailmap,
    InvalidName,
    InvalidEmail,
    ActorNotFound,
    SameMergeTarget,
    NoMergeTarget,
    StalePreview,
    CurrentIdentityChanged,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ActorMutationReview {
    pub action: ActorMutationAction,
    pub repository_id: String,
    pub preview_fingerprint: String,
    pub result_display_name: String,
    pub result_canonical_email: String,
    pub transferred_alias_emails: Vec<String>,
    pub affects_current_identity: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_identity_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ActorMutationPreviewResult {
    Ready {
        review: Box<ActorMutationReview>,
        commit_expectation: ActorCommitExpectation,
        #[serde(skip_serializing_if = "Option::is_none")]
        root_pointer_commit_expectation: Option<ActorCommitExpectation>,
    },
    Duplicate {
        canonical_email: String,
    },
    Blocked {
        reason: ActorMutationBlockReason,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ActorMutationApplyResult {
    Applied {
        canonical_email: String,
        catalog: ActorCatalog,
        current_identity_updated: bool,
        persistence: ActorPersistenceOutcome,
    },
    Duplicate {
        canonical_email: String,
    },
    Blocked {
        reason: ActorMutationBlockReason,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ActorPersistenceOutcome {
    pub mailmap: ExactPathPersistenceOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_pointer: Option<ExactPathPersistenceOutcome>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActorCommitExpectation {
    AutomaticIfSafe,
    Manual,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ActorMailmapSaveReview {
    pub repository_id: String,
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_pointer_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ActorMailmapSaveReviewResult {
    Clean,
    Ready {
        review: ActorMailmapSaveReview,
        requires_consent: bool,
    },
    Blocked {
        reason: ActorMutationBlockReason,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ActorMailmapSaveResult {
    Saved {
        persistence: ActorPersistenceOutcome,
    },
    Stale,
    Blocked {
        reason: ActorMutationBlockReason,
        message: String,
    },
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentActorsReadResult {
    pub project_path: String,
    pub resolution: AgentActorsReadResolution,
    pub owner_fingerprints: HashMap<String, String>,
    /// The built-in agents a binding can name, ready or not, in registry
    /// order.
    pub bindable_agents: Vec<AgentLabel>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentActorsReadResolution {
    pub actors: Vec<AgentActorRead>,
    pub diagnostics: Vec<AgentActorCatalogDiagnostic>,
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentActorRead {
    pub actor: AgentActor,
    pub owner_path: String,
    /// The effective mode of the Actor on this device; `None` is the
    /// agent's native default, and always for the participant's agent.
    pub mode: Option<ActorMode>,
    /// The version a write of this Actor expects: its definition and mode.
    pub version: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentActorCatalogSaveReview {
    pub owner_path: String,
    pub repository_id: String,
    pub catalog_fingerprint: String,
    pub target_state_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_pointer_fingerprint: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentActorCatalogSaveReviewResult {
    Clean,
    Ready {
        review: AgentActorCatalogSaveReview,
        requires_consent: bool,
    },
    Blocked {
        message: String,
    },
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentActorCatalogSaveResult {
    Saved {
        catalog: ExactPathPersistenceOutcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        root_pointer: Option<ExactPathPersistenceOutcome>,
    },
    Stale,
    Blocked {
        message: String,
    },
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentActorRoutineReference {
    pub routine_id: String,
    pub path: String,
    pub title: String,
    pub owner_path: String,
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentActorReferenceDiagnostic {
    pub owner_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentActorDeleteReferencePreview {
    pub project_path: String,
    pub actor_id: String,
    pub references: Vec<AgentActorRoutineReference>,
    pub diagnostics: Vec<AgentActorReferenceDiagnostic>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentActorMutationResult {
    Applied {
        /// The version of the Actor after the write; none once it is deleted.
        version: Option<String>,
        persistence: ExactPathPersistenceOutcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        root_pointer: Option<ExactPathPersistenceOutcome>,
    },
    /// The Actor changed since the window read it: nothing was written.
    Stale,
    Blocked {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentActorMutationInput {
    /// `mode`: the device mode of the new Actor; one for another agent than
    /// its binding, or for the participant's agent, is not kept.
    Create {
        actor: AgentActor,
        #[serde(default)]
        mode: Option<ActorMode>,
    },
    /// `mode`: the device mode after the update, `None` for the agent's
    /// native default; it is not kept once the binding has another agent.
    Update {
        actor: AgentActor,
        #[serde(default)]
        mode: Option<ActorMode>,
    },
    Delete {
        actor_id: String,
    },
    /// The local-only mode change of an existing Actor.
    SetMode {
        actor_id: String,
        #[serde(default)]
        mode: Option<ActorMode>,
    },
}

pub fn validate_registered_owner(
    project: &Path,
    owner: &Path,
) -> Result<(PathBuf, PathBuf), AppError> {
    let project = canonical_space_path(project)?;
    let owner = canonical_space_path(owner)?;
    svode_core::space_config::read(&owner)?;
    if project == owner {
        return Ok((project, owner));
    }

    let project_config = svode_core::space_config::read(&project)?;
    let registered = project_config
        .spaces
        .unwrap_or_default()
        .into_iter()
        .any(|space| {
            std::fs::canonicalize(project.join(space.path))
                .map(|path| path == owner)
                .unwrap_or(false)
        });
    if !registered {
        return Err(AppError::PathNotAccessible(owner.display().to_string()));
    }
    Ok((project, owner))
}

pub fn canonical_space_path(path: &Path) -> Result<PathBuf, AppError> {
    std::fs::canonicalize(path).map_err(|error| {
        AppError::General(format!(
            "failed to resolve agent actor Space {}: {error}",
            path.display()
        ))
    })
}
