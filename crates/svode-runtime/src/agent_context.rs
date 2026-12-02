pub mod host;
pub mod state;

use svode_core::agent_context::model::{AgentContextSnapshot, MarkdownPreview};
use svode_core::agent_context::scanner::skill_files::SkillFilesBranch;

use crate::{Address, error::AppError, registry::operations};

operations! {
    capability AgentContext;
    trait AgentContextOperations {
        GetItems => agent_context_get_items(project_path: String, space_path: String)
            -> ContextProjection, AppError; Space, Read;
            |p| Address::SpaceConfig { space: &p.space_path, project: Some(&p.project_path) };
            @channel ["projectPath" => project_path, "spacePath" => space_path];
        RefreshItems => agent_context_refresh_items(project_path: String, space_path: String)
            -> ContextProjection, AppError; Space, Read;
            |p| Address::SpaceConfig { space: &p.space_path, project: Some(&p.project_path) };
            @channel ["projectPath" => project_path, "spacePath" => space_path];
        // The owner admits a skill only by a handle from a published Context snapshot.
        ListSkillFiles => agent_context_list_skill_files(item_id: String, path: String)
            -> SkillFilesBranch, AppError; Host, Read; |_p| Address::Host; @channel [];
        ReadSkillFile => agent_context_read_skill_file(item_id: String, path: String)
            -> MarkdownPreview, AppError; Host, Read; |_p| Address::Host; @channel [];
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
