use std::collections::BTreeMap;
use std::future::Future;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use svode_core::collections::engine::ItemSchemaResponse;
use svode_core::collections::unique_id_duplicates::UniqueIdDuplicate;
use svode_core::content_tree::owner::ScopeOwnerFacts;
use svode_core::content_tree::{TreeChildNode, TreeNode};
use svode_core::index::backlinks::{BacklinkInfo, LinkValidation};
use svode_core::page::store::{Page, PageDetailState, WriteResult};
use svode_core::structure::{ConvertToCollectionOutcome, MovePageOutcome};

use crate::error::AppError;
use crate::{Address, AddressResolver, Capability, Kind, RuntimeError, Scope};

// Keep wire names, signatures, classification and dispatch in the same table.
macro_rules! operations {
    ($(
        trait $host:ident {
            $($variant:ident => $method:ident($($param:ident: $ty:ty),+)
              -> $result:ty, $error:ty; $scope:ident, $kind:ident;
              |$args:ident| $address:expr;)*
        }
    )+) => {
        $(#[allow(clippy::too_many_arguments)]
        pub trait $host {
            $(
                fn $method(&self, $($param: $ty),+)
                    -> impl Future<Output = Result<$result, $error>> + Send;
            )*
        })+

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Operation { $($($variant,)*)+ }

        impl Operation {
            pub const ALL: &[Self] = &[$($(Self::$variant,)*)+];

            pub(crate) fn lookup(name: &str) -> Option<Self> {
                match name {
                    $($(stringify!($method) => Some(Self::$variant),)*)+
                    _ => None,
                }
            }

            pub fn name(self) -> &'static str {
                match self { $($(Self::$variant => stringify!($method),)*)+ }
            }

            pub fn capability(self) -> Capability {
                Capability::Pages
            }

            pub fn scope(self) -> Scope {
                match self {
                    $($(Self::$variant => Scope::$scope,)*)+
                }
            }

            pub fn kind(self) -> Kind {
                match self {
                    $($(Self::$variant => Kind::$kind,)*)+
                }
            }

            pub(crate) async fn dispatch(
                self,
                host: &(impl $($host +)+ AddressResolver + Sync),
                params: Value,
            ) -> Result<String, RuntimeError> {
                match self {
                    $($(
                        Self::$variant => {
                            #[derive(Deserialize)]
                            #[serde(rename_all = "camelCase")]
                            struct Parameters { $($param: $ty),+ }

                            let $args: Parameters = serde_json::from_value(params)
                                .map_err(|error| RuntimeError::InvalidParameters {
                                    message: error.to_string(),
                                })?;
                            host.admit($address).await?;
                            let Parameters { $($param),+ } = $args;
                            let result = host.$method($($param),+).await?;
                            serde_json::to_string(&result).map_err(|error| {
                                RuntimeError::ResponseEncoding { message: error.to_string() }
                            })
                        }
                    )*)+
                }
            }
        }
    };
}

macro_rules! space_address {
    ($args:ident) => {
        Address::Space {
            space: &$args.space,
            project: None,
        }
    };
    ($args:ident, project) => {
        Address::Space {
            space: &$args.space,
            project: $args.project_path.as_deref(),
        }
    };
}

operations! {
    trait PageOperations {
        ListContentTree => list_content_tree(space: String)
          -> Vec<TreeNode>, AppError; Space, Read; |p| space_address!(p);
        ListTreeChildren => list_tree_children(space: String, parent_path: Option<String>)
          -> Vec<TreeChildNode>, TreeLoadError; Space, Read; |p| space_address!(p);
        GetScopeOwnerFacts => get_scope_owner_facts(space: String, path: String)
          -> ScopeOwnerFacts, AppError; Space, Read; |p| space_address!(p);
        GetPageDetailState => get_page_detail_state(space: String, path: String)
          -> PageDetailState, AppError; Space, Read; |p| space_address!(p);
        CreatePage => create_page(space: String, parent_path: Option<String>, title: String,
          contextual_defaults: Option<IndexMap<String, Value>>, allocate_unique_title: Option<bool>,
          as_readme: Option<bool>, project_path: Option<String>)
          -> Page, AppError; Space, Create; |p| space_address!(p, project);
        CreateCollection => create_collection(space: String, parent_path: Option<String>,
          title: String, project_path: Option<String>)
          -> Page, AppError; Space, Create; |p| space_address!(p, project);
        CreateFolder => create_folder(space: String, parent_path: Option<String>, name: String,
          project_path: Option<String>)
          -> String, AppError; Space, Create; |p| space_address!(p, project);
        ReadPage => read_page(space: String, path: String)
          -> PageRead, AppError; Space, Read; |p| space_address!(p);
        GetPageSchema => get_page_schema(space: String, file_path: String)
          -> Option<PageSchemaRead>, AppError; Space, Read; |p| space_address!(p);
        UpdatePageField => update_page_field(space: String, file_path: String, field: String,
          value: Value, project_path: Option<String>)
          -> Page, AppError; Space, Change; |p| space_address!(p, project);
        WritePageBody => write_page_body(space: String, path: String, content: String,
          project_path: Option<String>, source_version: Option<String>)
          -> WriteResult, AppError; Space, Change; |p| space_address!(p, project);
        RestorePageFile => restore_page_file(space: String, path: String, content: Option<String>,
          page: Option<RestorePageInput>, project_path: Option<String>)
          -> WriteResult, AppError; Space, Create; |p| space_address!(p, project);
        DeleteContent => delete_content(space: String, path: String, project_path: Option<String>)
          -> (), AppError; Space, Change; |p| space_address!(p, project);
        RenameContent => rename_content(space: String, from: String, to: String,
          project_path: Option<String>)
          -> Vec<String>, AppError; Space, Change; |p| space_address!(p, project);
        MoveContent => move_content(space: String, from: String, to_parent: String,
          project_path: Option<String>)
          -> MovePageOutcome, AppError; Space, Change; |p| space_address!(p, project);
        GetBacklinks => get_backlinks(space: String, target_path: String, project_path: Option<String>)
          -> Vec<BacklinkInfo>, AppError; Space, Read; |p| space_address!(p, project);
        RebuildBacklinks => rebuild_backlinks(space: String)
          -> (), AppError; Space, Change; |p| space_address!(p);
        ValidateLinks => validate_links(space: String, path: String, project_path: Option<String>)
          -> Vec<LinkValidation>, AppError; Space, Read; |p| space_address!(p, project);
    }
    trait StructureOperations {
        ConvertPageToFolder => convert_page_to_folder(space: String, file_path: String,
          project_path: Option<String>)
          -> Page, AppError; Space, Change; |p| space_address!(p, project);
        ConvertToCollection => convert_to_collection(space: String, path: String,
          project_path: Option<String>)
          -> ConvertToCollectionOutcome, AppError; Space, Change; |p| space_address!(p, project);
        ConvertPageToLeaf => convert_page_to_leaf(space: String, file_path: String,
          project_path: Option<String>)
          -> Page, AppError; Space, Change; |p| space_address!(p, project);
        ConvertBareFolderToCollection => convert_bare_folder_to_collection(space: String,
          folder_path: String, project_path: Option<String>)
          -> Page, AppError; Space, Change; |p| space_address!(p, project);
        DuplicatePage => duplicate_page(space: String, file_path: String,
          project_path: Option<String>)
          -> Page, AppError; Space, Create; |p| space_address!(p, project);
    }
    trait LinkOperations {
        SaveTreeOrder => save_tree_order(space: String, order: BTreeMap<String, Vec<String>>,
          project_path: Option<String>)
          -> (), AppError; Space, Change; |p| space_address!(p, project);
        ResolveDocLink => resolve_doc_link(project_path: String, source_space_id: Option<String>,
          source_path: String, url: String)
          -> ResolvedDocLink, AppError; Project, Read; |p| Address::Project(&p.project_path);
        MakeRelativeLink => make_relative_link(source_doc_path: String, target_doc_path: String)
          -> String, AppError; Project, Read;
          |p| Address::DocumentPair { source: &p.source_doc_path, target: &p.target_doc_path };
        SuggestLinkFix => suggest_link_fix(project_path: String, target_space_id: Option<String>,
          broken_path: String)
          -> Vec<LinkFixSuggestion>, AppError; Project, Read; |p| Address::Project(&p.project_path);
    }
    trait WatchOperations {
        WatchSpace => watch_space(space: String, watch_files: Option<bool>)
          -> (), AppError; Space, Subscription; |p| space_address!(p);
        UnwatchSpace => unwatch_space(space: String)
          -> (), AppError; Space, Subscription; |p| Address::ReleaseSpace;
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
