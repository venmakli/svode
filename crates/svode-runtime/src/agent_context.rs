use svode_core::agent_context::model::{AgentContextSnapshot, MarkdownPreview};
use svode_core::agent_context::scanner::skill_files::SkillFilesBranch;

use crate::{Address, error::AppError, registry::operations};

operations! {
    capability AgentContext;
    trait AgentContextOperations {
        GetItems => agent_context_get_items(project_path: String, space_path: String)
            -> AgentContextSnapshot, AppError; Space, Read;
            |p| Address::SpaceConfig { space: &p.space_path, project: Some(&p.project_path) };
        RefreshItems => agent_context_refresh_items(project_path: String, space_path: String)
            -> AgentContextSnapshot, AppError; Space, Read;
            |p| Address::SpaceConfig { space: &p.space_path, project: Some(&p.project_path) };
        // The owner admits a skill only by a handle from a published Context snapshot.
        ListSkillFiles => agent_context_list_skill_files(item_id: String, path: String)
            -> SkillFilesBranch, AppError; Host, Read; |_p| Address::Host;
        ReadSkillFile => agent_context_read_skill_file(item_id: String, path: String)
            -> MarkdownPreview, AppError; Host, Read; |_p| Address::Host;
    }
}
