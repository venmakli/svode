mod link_fix;
pub mod link_resolution;
pub mod operations_host;
pub mod structural;
pub mod writes;

use std::collections::BTreeMap;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;
use svode_core::collections::engine::ItemSchemaResponse;
use svode_core::collections::unique_id_duplicates::UniqueIdDuplicate;
use svode_core::content_tree::owner::ScopeOwnerFacts;
use svode_core::content_tree::{TreeChildNode, TreeNode};
use svode_core::index::backlinks::{BacklinkInfo, LinkValidation};
use svode_core::page::store::{Page, PageDetailState, WriteResult};
use svode_core::structure::{ConvertToCollectionOutcome, MovePageOutcome};

use crate::error::AppError;
use crate::registry::{operations, space_address};
use crate::{Address, RuntimeError};

operations! {
    capability Pages;
    trait PageOperations {
        ListContentTree => list_content_tree(space: String)
          -> Vec<TreeNode>, AppError; Space, Read; |p| space_address!(p);
          @channel ["space" => space_path];
        ListTreeChildren => list_tree_children(space: String, parent_path: Option<String>)
          -> Vec<TreeChildNode>, TreeLoadError; Space, Read; |p| space_address!(p);
          @contained ["parentPath"];
          @channel ["space" => space_path];
        GetScopeOwnerFacts => get_scope_owner_facts(space: String, path: String)
          -> ScopeOwnerFacts, AppError; Space, Read; |p| space_address!(p);
          @contained ["path"];
          @channel ["space" => space_path];
        GetPageDetailState => get_page_detail_state(space: String, path: String)
          -> PageDetailState, AppError; Space, Read; |p| space_address!(p);
          @contained ["path"];
          @channel ["space" => space_path];
        CreatePage => create_page(space: String, parent_path: Option<String>, title: String,
          contextual_defaults: Option<IndexMap<String, Value>>, allocate_unique_title: Option<bool>,
          as_readme: Option<bool>, project_path: Option<String>)
          -> Page, AppError; Space, Create; |p| space_address!(p, project);
          @contained ["parentPath"];
          @channel ["space" => space_path, "projectPath" => project_path];
        CreateCollection => create_collection(space: String, parent_path: Option<String>,
          title: String, project_path: Option<String>)
          -> Page, AppError; Space, Create; |p| space_address!(p, project);
          @contained ["parentPath"];
          @channel ["space" => space_path, "projectPath" => project_path];
        CreateFolder => create_folder(space: String, parent_path: Option<String>, name: String,
          project_path: Option<String>)
          -> String, AppError; Space, Create; |p| space_address!(p, project);
          @contained ["parentPath"];
          @channel ["space" => space_path, "projectPath" => project_path];
        ReadPage => read_page(space: String, path: String)
          -> PageRead, AppError; Space, Read; |p| space_address!(p);
          @contained ["path"];
          @channel ["space" => space_path];
        GetPageSchema => get_page_schema(space: String, file_path: String)
          -> Option<PageSchemaRead>, AppError; Space, Read; |p| space_address!(p);
          @contained ["filePath"];
          @channel ["space" => space_path];
        UpdatePageField => update_page_field(space: String, file_path: String, field: String,
          value: Value, project_path: Option<String>)
          -> Page, AppError; Space, Change; |p| space_address!(p, project);
          @contained ["filePath"];
          @channel ["space" => space_path, "projectPath" => project_path];
        WritePageBody => write_page_body(space: String, path: String, content: String,
          project_path: Option<String>, source_version: Option<String>)
          -> WriteResult, AppError; Space, Change; |p| space_address!(p, project);
          @version "sourceVersion";
          @contained ["path"];
          @channel ["space" => space_path, "projectPath" => project_path];
        RestorePageFile => restore_page_file(space: String, path: String, content: Option<String>,
          page: Option<RestorePageInput>, project_path: Option<String>)
          -> WriteResult, AppError; Space, Create; |p| space_address!(p, project);
          @contained ["path"];
          @channel ["space" => space_path, "projectPath" => project_path];
        DeleteContent => delete_content(space: String, path: String, project_path: Option<String>)
          -> (), AppError; Space, Change; |p| space_address!(p, project);
          @contained ["path"];
          @channel ["space" => space_path, "projectPath" => project_path];
        RenameContent => rename_content(space: String, from: String, to: String,
          project_path: Option<String>)
          -> Vec<String>, AppError; Space, Change; |p| space_address!(p, project);
          @contained ["from", "to"];
          @channel ["space" => space_path, "projectPath" => project_path];
        MoveContent => move_content(space: String, from: String, to_parent: String,
          project_path: Option<String>)
          -> MovePageOutcome, AppError; Space, Change; |p| space_address!(p, project);
          @contained ["from", "toParent"];
          @channel ["space" => space_path, "projectPath" => project_path];
        GetBacklinks => get_backlinks(space: String, target_path: String, project_path: Option<String>)
          -> Vec<BacklinkInfo>, AppError; Space, Read; |p| space_address!(p, project);
          @contained ["targetPath"];
          @channel ["space" => space_path, "projectPath" => project_path];
        RebuildBacklinks => rebuild_backlinks(space: String)
          -> (), AppError; Space, Change; |p| space_address!(p);
          @channel ["space" => space_path];
        ValidateLinks => validate_links(space: String, path: String, project_path: Option<String>)
          -> Vec<LinkValidation>, AppError; Space, Read; |p| space_address!(p, project);
          @contained ["path"];
          @channel ["space" => space_path, "projectPath" => project_path];
    }
    trait StructureOperations {
        ConvertPageToFolder => convert_page_to_folder(space: String, file_path: String,
          project_path: Option<String>)
          -> Page, AppError; Space, Change; |p| space_address!(p, project);
          @contained ["filePath"];
          @channel ["space" => space_path, "projectPath" => project_path];
        ConvertToCollection => convert_to_collection(space: String, path: String,
          project_path: Option<String>)
          -> ConvertToCollectionOutcome, AppError; Space, Change; |p| space_address!(p, project);
          @contained ["path"];
          @channel ["space" => space_path, "projectPath" => project_path];
        ConvertPageToLeaf => convert_page_to_leaf(space: String, file_path: String,
          project_path: Option<String>)
          -> Page, AppError; Space, Change; |p| space_address!(p, project);
          @contained ["filePath"];
          @channel ["space" => space_path, "projectPath" => project_path];
        ConvertBareFolderToCollection => convert_bare_folder_to_collection(space: String,
          folder_path: String, project_path: Option<String>)
          -> Page, AppError; Space, Change; |p| space_address!(p, project);
          @contained ["folderPath"];
          @channel ["space" => space_path, "projectPath" => project_path];
        DuplicatePage => duplicate_page(space: String, file_path: String,
          project_path: Option<String>)
          -> Page, AppError; Space, Create; |p| space_address!(p, project);
          @contained ["filePath"];
          @channel ["space" => space_path, "projectPath" => project_path];
    }
    trait LinkOperations {
        SaveTreeOrder => save_tree_order(space: String, order: BTreeMap<String, Vec<String>>,
          project_path: Option<String>)
          -> (), AppError; Space, Change; |p| space_address!(p, project);
          @channel ["space" => space_path, "projectPath" => project_path];
        ResolveDocLink => resolve_doc_link(project_path: String, source_space_id: Option<String>,
          source_path: String, url: String)
          -> ResolvedDocLink, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        MakeRelativeLink => make_relative_link(source_doc_path: String, target_doc_path: String)
          -> String, AppError; Project, Read;
          |p| Address::DocumentPair { source: &p.source_doc_path, target: &p.target_doc_path };
          @relative ["sourceDocPath", "targetDocPath"];
          @channel [];
        SuggestLinkFix => suggest_link_fix(project_path: String, target_space_id: Option<String>,
          broken_path: String)
          -> Vec<LinkFixSuggestion>, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
    }
    trait WatchOperations {
        WatchSpace => watch_space(space: String, watch_files: Option<bool>)
          -> (), AppError; Space, Subscription; |p| space_address!(p);
          @channel ["space" => space_path];
        UnwatchSpace => unwatch_space(space: String)
          -> (), AppError; Space, Subscription; |p| Address::ReleaseSpace(Some(&p.space));
          @channel ["space" => space_path];
    }
}

/// A page with the version of the bytes it was read from, the baseline
/// of the editor's next body write.
#[derive(Debug, Serialize)]
pub struct PageRead {
    #[serde(flatten)]
    pub page: Page,
    pub source_version: Option<String>,
}

impl From<Page> for PageRead {
    fn from(page: Page) -> Self {
        let source_version = page
            .source_version
            .as_ref()
            .map(|version| version.as_str().to_string());
        Self {
            page,
            source_version,
        }
    }
}

/// The schema of a Collection item with the other item that holds its
/// `unique_id` number.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSchemaRead {
    #[serde(flatten)]
    pub response: ItemSchemaResponse,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_id_duplicate: Option<UniqueIdDuplicate>,
}

/// The Page an open session holds when its file disappeared: the body and
/// metadata with the unsaved edits and the version it last read.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePageInput {
    pub body: String,
    pub meta: RestorePageMetaInput,
    pub source_version: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
pub struct RestorePageMetaInput {
    pub title: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub cover: Option<svode_core::page::Cover>,
    #[serde(default)]
    pub extra: svode_core::page::frontmatter::FrontmatterFields,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedDocLink {
    pub target_space_id: Option<String>,
    pub target_space_path: Option<String>,
    pub target_path: Option<String>,
    pub status: String,
    pub exists: bool,
    pub space_name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkFixSuggestion {
    pub path: String,
    pub label: String,
    pub reason: String,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TreeLoadError {
    Missing {
        path: String,
    },
    Hidden {
        path: String,
    },
    Unavailable {
        message: String,
        /// Boxed so that the error of a tree load stays small.
        #[serde(skip)]
        source: Box<AppError>,
    },
}

impl From<svode_core::content_tree::TreeLoadError> for TreeLoadError {
    fn from(error: svode_core::content_tree::TreeLoadError) -> Self {
        use svode_core::content_tree::TreeLoadError as CoreError;
        match error {
            CoreError::Missing { path } => Self::Missing { path },
            CoreError::Hidden { path } => Self::Hidden { path },
            CoreError::Unavailable { source, .. } => {
                let source = AppError::from(source);
                Self::Unavailable {
                    message: source.to_string(),
                    source: Box::new(source),
                }
            }
        }
    }
}

impl From<TreeLoadError> for RuntimeError {
    fn from(error: TreeLoadError) -> Self {
        let code = match &error {
            TreeLoadError::Missing { .. } => "missing",
            TreeLoadError::Hidden { .. } => "hidden",
            TreeLoadError::Unavailable { .. } => "unavailable",
        };
        Self::operation(code, error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Capability, Kind, Scope};

    #[test]
    fn each_page_operation_has_one_registry_name() {
        use std::collections::HashSet;
        let mut names = HashSet::new();
        for operation in Operation::ALL {
            assert!(names.insert(operation.name()));
            assert_eq!(Operation::lookup(operation.name()), Some(*operation));
            assert_eq!(operation.capability(), Capability::Pages);
        }
        assert_eq!(names.len(), 29);
        assert_eq!(Operation::WritePageBody.kind(), Kind::Change);
        assert_eq!(Operation::WatchSpace.kind(), Kind::Subscription);
        assert_eq!(Operation::ResolveDocLink.scope(), Scope::Project);
        assert_eq!(Operation::lookup("greet"), None);
    }

    #[test]
    fn runtime_failures_preserve_legacy_page_evidence() {
        let stale = RuntimeError::from(AppError::SourceStale {
            path: "Page.md".into(),
        });
        let stale = serde_json::to_value(stale).unwrap();
        assert_eq!(stale["code"], "source_stale");
        assert_eq!(stale["evidence"]["kind"], "source_stale");
        assert_eq!(stale["evidence"]["path"], "Page.md");

        let missing = RuntimeError::from(AppError::FileNotFound("Page.md".into()));
        let missing = serde_json::to_value(missing).unwrap();
        assert_eq!(missing["code"], "file_not_found");
        assert_eq!(missing["evidence"], "File not found: Page.md");

        let tree = RuntimeError::from(TreeLoadError::Hidden {
            path: "docs".into(),
        });
        let tree = serde_json::to_value(tree).unwrap();
        assert_eq!(
            tree["evidence"],
            serde_json::json!({ "kind": "hidden", "path": "docs" })
        );
    }
}
