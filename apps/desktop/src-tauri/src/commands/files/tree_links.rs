//! Local runtime host for tree UI state and document-link resolution.

use super::*;
use crate::runtime::LocalRuntime;
use svode_runtime::pages::LinkOperations;

/// The authorized part of [`save_tree_order`]: write the sections and record
/// an automatic version only when the file changed.
pub(super) async fn save_order_sections(
    space: &str,
    sections: BTreeMap<String, Vec<String>>,
    project_path: Option<&str>,
    autocommit: &AutocommitService,
) -> Result<(), AppError> {
    let changed = scope_authorized_mutation_paths(vec![PathBuf::from(space)], async {
        crate::space::content_tree::replace_order_sections(Path::new(space), sections)
    })
    .await?;
    if changed {
        maybe_autocommit_structural_paths(
            autocommit,
            project_path,
            space,
            StructuralChange::new(StructuralOp::Reorder),
            vec![order_path(space)],
        );
    }
    Ok(())
}

impl LinkOperations for LocalRuntime<'_> {
    /// Replace the passed order sections of a Space (folder key -> child names);
    /// other sections of its order.json stay as they are.
    async fn save_tree_order(
        &self,
        space: String,
        order: BTreeMap<String, Vec<String>>,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let app = self.app;
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        require_repository_mutation(app, Path::new(&space)).await?;
        save_order_sections(&space, order, project_path.as_deref(), &autocommit).await
    }

    async fn resolve_doc_link(
        &self,
        project_path: String,
        source_space_id: Option<String>,
        source_path: String,
        url: String,
    ) -> Result<ResolvedDocLink, AppError> {
        let index_state = self.app.state::<IndexState>();
        index_state
            .resolve_doc_link(
                Path::new(&project_path),
                source_space_id.as_deref(),
                &source_path,
                &url,
            )
            .await
    }

    async fn make_relative_link(
        &self,
        source_doc_path: String,
        target_doc_path: String,
    ) -> Result<String, AppError> {
        Ok(svode_core::index::backlinks::make_relative_link_between(
            Path::new(&source_doc_path),
            Path::new(&target_doc_path),
        ))
    }

    async fn suggest_link_fix(
        &self,
        project_path: String,
        target_space_id: Option<String>,
        broken_path: String,
    ) -> Result<Vec<LinkFixSuggestion>, AppError> {
        let index_state = self.app.state::<IndexState>();
        let git_state = self.app.state::<GitState>();
        let project = Path::new(&project_path);
        let target_dir = index_state
            .space_path_of(project, target_space_id.as_deref())
            .await?;
        let broken_path = normalize_repo_relative(&broken_path, RootMode::Reject)?;

        let cli = require_cli(&git_state).ok();
        link_fix::suggestions(cli.as_ref(), &target_dir, &broken_path).await
    }
}
