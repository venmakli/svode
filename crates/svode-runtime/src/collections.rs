pub mod operations_host;
pub mod read;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;
use svode_core::collections::engine::{
    CollectionInfo, CollectionSchema, Column, Filter, PropertyOption, PropertyType,
    RelationBacklink, RelationTwoWayDiagnostics, ResolvedRelation, SchemaMutationWarning, Sort,
    View,
};
use svode_core::collections::unique_id_duplicates::UniqueIdDuplicate;
use svode_core::page::store::Page;
use svode_core::page::templates::{TemplateInfo, TemplateKind};

use crate::error::AppError;
use crate::registry::operations;

operations! {
    routes svode_protocol::routing::operations;
    trait CollectionOperations {
        ListTemplates => list_templates(space: String, collection_path: String)
          -> Vec<TemplateInfo>, AppError;
          @contained ["collectionPath"];
        CreateTemplate => create_template(space: String, collection_path: String, title: String,
          kind: TemplateKind, project_path: Option<String>)
          -> String, AppError;
          @contained ["collectionPath"];
        DeleteTemplate => delete_template(space: String, collection_path: String,
          template_slug: String, project_path: Option<String>)
          -> (), AppError;
          @contained ["collectionPath"];
        DuplicateTemplate => duplicate_template(space: String, collection_path: String,
          template_slug: String, project_path: Option<String>)
          -> String, AppError;
          @contained ["collectionPath"];
        InstantiateTemplate => instantiate_template(space: String, collection_path: String,
          template_slug: String, parent_dir: String, initial_title: Option<String>,
          allocate_unique_title: Option<bool>, force_folder: bool,
          contextual_defaults: Option<IndexMap<String, Value>>, project_path: Option<String>)
          -> Page, AppError;
          @contained ["collectionPath", "parentDir"];
        SetDefaultTemplate => set_default_template(space: String, collection_path: String,
          template_slug: Option<String>, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        ReorderTemplates => reorder_templates(space: String, collection_path: String,
          new_order: Vec<String>, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        AddView => add_view(space: String, collection_path: String, view: View,
          position: Option<usize>, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        RenameView => rename_view(space: String, collection_path: String, old_name: String,
          new_name: String, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        UpdateView => update_view(space: String, collection_path: String, view_name: String,
          patch: Value, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        DeleteView => delete_view(space: String, collection_path: String, view_name: String,
          project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        DuplicateView => duplicate_view(space: String, collection_path: String, view_name: String,
          new_name: String, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        ReorderViews => reorder_views(space: String, collection_path: String, new_order: Vec<String>,
          project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        ListCollectionViewItems => list_collection_view_items(space: String, collection_path: String,
          view_name: String, include_nested: Option<bool>, project_path: Option<String>)
          -> Vec<CollectionItemRead>, AppError;
          @contained ["collectionPath"];
        QueryCollectionItems => query_collection_items(space: String, collection_path: String,
          filters: Option<Vec<Filter>>, sort: Option<Vec<Sort>>, include_nested: Option<bool>,
          limit: Option<i64>, offset: Option<i64>, project_path: Option<String>)
          -> Vec<CollectionItemRead>, AppError;
          @contained ["collectionPath"];
        ResolveRelation => resolve_relation(space: String, relation: String, value: String,
          project_path: Option<String>)
          -> Option<ResolvedRelation>, AppError;
        ResolveRelationsBatch => resolve_relations_batch(space: String, relation: String,
          values: Vec<String>, project_path: Option<String>)
          -> Vec<Option<ResolvedRelation>>, AppError;
        QueryRelationBacklinks => query_relation_backlinks(space: String, target_path: String,
          source_collection_path: Option<String>, source_column: Option<String>)
          -> Vec<RelationBacklink>, AppError;
          @contained ["targetPath", "sourceCollectionPath"];
        DiagnoseTwoWayRelation => diagnose_two_way_relation(space: String, collection_path: String,
          column: String, project_path: Option<String>)
          -> RelationTwoWayDiagnostics, AppError;
          @contained ["collectionPath"];
        RepairTwoWayRelation => repair_two_way_relation(space: String, collection_path: String,
          column: String, strategy: String, reverse_column: Option<String>,
          project_path: Option<String>)
          -> (), AppError;
          @contained ["collectionPath"];
        ListCollections => list_collections(space: String)
          -> Vec<CollectionInfo>, AppError;
    }
    trait SchemaOperations {
        AddSchemaColumn => add_schema_column(space: String, collection_path: String, column: Column,
          project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        ChangeSchemaType => change_schema_type(space: String, collection_path: String,
          column_name: String, new_type: PropertyType, conversion_strategy: Option<Value>,
          project_path: Option<String>)
          -> ChangeSchemaTypeResult, AppError;
          @contained ["collectionPath"];
        AssignUniqueId => assign_unique_id(space: String, file_path: String,
          project_path: Option<String>)
          -> Page, AppError;
          @contained ["filePath"];
        NormalizeUniqueIdCounter => normalize_unique_id_counter(space: String,
          collection_path: String, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        RenameSchemaColumn => rename_schema_column(space: String, collection_path: String,
          old_name: String, new_name: String, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        UpdateSchemaColumn => update_schema_column(space: String, collection_path: String,
          column_name: String, patch: Value, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        DeleteSchemaColumn => delete_schema_column(space: String, collection_path: String,
          column_name: String, delete_values: Option<bool>, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        AddOption => add_option(space: String, collection_path: String, column_name: String,
          option: PropertyOption, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        RenameOption => rename_option(space: String, collection_path: String, column_name: String,
          old_option_name: String, new_option_name: String, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        DeleteOption => delete_option(space: String, collection_path: String, column_name: String,
          option_name: String, delete_values: Option<bool>, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        UpdateOption => update_option(space: String, collection_path: String, column_name: String,
          option_name: String, option: Option<PropertyOption>, patch: Option<Value>,
          project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        PromoteOrphan => promote_orphan(space: String, collection_path: String, file_path: String,
          field: String, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath", "filePath"];
        ClearFieldValues => clear_field_values(space: String, collection_path: String, field: String,
          project_path: Option<String>)
          -> (), AppError;
          @contained ["collectionPath"];
        ClearOptionValues => clear_option_values(space: String, collection_path: String,
          column_name: String, option_name: Option<String>, option_names: Option<Vec<String>>,
          project_path: Option<String>)
          -> (), AppError;
          @contained ["collectionPath"];
        ReplaceOptionValues => replace_option_values(space: String, collection_path: String,
          column_name: String, old_option_name: String, new_option_name: String,
          project_path: Option<String>)
          -> (), AppError;
          @contained ["collectionPath"];
        UpdateSystemFieldLabel => update_system_field_label(space: String, collection_path: String,
          field: String, label: Option<String>, project_path: Option<String>)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
        GetCollectionSchema => get_collection_schema(space: String, collection_path: String)
          -> CollectionSchema, AppError;
          @contained ["collectionPath"];
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSchemaTypeResult {
    pub schema: CollectionSchema,
    pub warnings: Vec<SchemaMutationWarning>,
}

/// A Collection item with the other item that holds its `unique_id` number.
#[derive(Debug, Serialize)]
pub struct CollectionItemRead {
    #[serde(flatten)]
    pub item: Page,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_id_duplicate: Option<UniqueIdDuplicate>,
}
