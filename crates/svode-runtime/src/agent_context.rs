pub mod host;
pub mod state;

use svode_core::agent_context::model::{AgentContextSnapshot, MarkdownPreview};
use svode_core::agent_context::scanner::skill_files::SkillFilesBranch;

use crate::{error::AppError, registry::operations};

operations! {
    routes svode_protocol::routing::operations;
    trait AgentContextOperations {
        GetItems => agent_context_get_items(project_path: String, space_path: String)
            -> ContextProjection, AppError;
        RefreshItems => agent_context_refresh_items(project_path: String, space_path: String)
            -> ContextProjection, AppError;
        // The owner admits a skill only by a handle from a published Context snapshot.
        ListSkillFiles => agent_context_list_skill_files(item_id: String, path: String)
            -> SkillFilesBranch, AppError;
        ReadSkillFile => agent_context_read_skill_file(item_id: String, path: String)
            -> MarkdownPreview, AppError;
    }
}

/// The target is on the execution machine and, for its personal layer, owned
/// by the authenticated participant. Neither identity comes from arguments.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextProjection {
    #[serde(flatten)]
    pub snapshot: AgentContextSnapshot,
    pub machine_id: uuid::Uuid,
    pub participant_id: uuid::Uuid,
}
