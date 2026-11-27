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
use crate::registry::{operations, space_address};

operations! {
    capability Collections;
    trait CollectionOperations {
        ListTemplates => list_templates(space: String, collection_path: String)
          -> Vec<TemplateInfo>, AppError; Space, Read; |p| space_address!(p);
        CreateTemplate => create_template(space: String, collection_path: String, title: String,
          kind: TemplateKind, project_path: Option<String>)
          -> String, AppError; Space, Create; |p| space_address!(p, project);
        DeleteTemplate => delete_template(space: String, collection_path: String,
          template_slug: String, project_path: Option<String>)
          -> (), AppError; Space, Change; |p| space_address!(p, project);
        DuplicateTemplate => duplicate_template(space: String, collection_path: String,
          template_slug: String, project_path: Option<String>)
          -> String, AppError; Space, Create; |p| space_address!(p, project);
        InstantiateTemplate => instantiate_template(space: String, collection_path: String,
          template_slug: String, parent_dir: String, initial_title: Option<String>,
          allocate_unique_title: Option<bool>, force_folder: bool,
          contextual_defaults: Option<IndexMap<String, Value>>, project_path: Option<String>)
          -> Page, AppError; Space, Create; |p| space_address!(p, project);
        SetDefaultTemplate => set_default_template(space: String, collection_path: String,
          template_slug: Option<String>, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        ReorderTemplates => reorder_templates(space: String, collection_path: String,
          new_order: Vec<String>, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        AddView => add_view(space: String, collection_path: String, view: View,
          position: Option<usize>, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Create; |p| space_address!(p, project);
        RenameView => rename_view(space: String, collection_path: String, old_name: String,
          new_name: String, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        UpdateView => update_view(space: String, collection_path: String, view_name: String,
          patch: Value, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        DeleteView => delete_view(space: String, collection_path: String, view_name: String,
          project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        DuplicateView => duplicate_view(space: String, collection_path: String, view_name: String,
          new_name: String, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Create; |p| space_address!(p, project);
        ReorderViews => reorder_views(space: String, collection_path: String, new_order: Vec<String>,
          project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        ListCollectionViewItems => list_collection_view_items(space: String, collection_path: String,
          view_name: String, include_nested: Option<bool>, project_path: Option<String>)
          -> Vec<CollectionItemRead>, AppError; Space, Read; |p| space_address!(p, project);
        QueryCollectionItems => query_collection_items(space: String, collection_path: String,
          filters: Option<Vec<Filter>>, sort: Option<Vec<Sort>>, include_nested: Option<bool>,
          limit: Option<i64>, offset: Option<i64>, project_path: Option<String>)
          -> Vec<CollectionItemRead>, AppError; Space, Read; |p| space_address!(p, project);
        ResolveRelation => resolve_relation(space: String, relation: String, value: String,
          project_path: Option<String>)
          -> Option<ResolvedRelation>, AppError; Space, Read; |p| space_address!(p, project);
        ResolveRelationsBatch => resolve_relations_batch(space: String, relation: String,
          values: Vec<String>, project_path: Option<String>)
          -> Vec<Option<ResolvedRelation>>, AppError; Space, Read; |p| space_address!(p, project);
        QueryRelationBacklinks => query_relation_backlinks(space: String, target_path: String,
          source_collection_path: Option<String>, source_column: Option<String>)
          -> Vec<RelationBacklink>, AppError; Space, Read; |p| space_address!(p);
        DiagnoseTwoWayRelation => diagnose_two_way_relation(space: String, collection_path: String,
          column: String, project_path: Option<String>)
          -> RelationTwoWayDiagnostics, AppError; Space, Read; |p| space_address!(p, project);
        RepairTwoWayRelation => repair_two_way_relation(space: String, collection_path: String,
          column: String, strategy: String, reverse_column: Option<String>,
          project_path: Option<String>)
          -> (), AppError; Space, Change; |p| space_address!(p, project);
        ListCollections => list_collections(space: String)
          -> Vec<CollectionInfo>, AppError; Space, Read; |p| space_address!(p);
    }
    trait SchemaOperations {
        AddSchemaColumn => add_schema_column(space: String, collection_path: String, column: Column,
          project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Create; |p| space_address!(p, project);
        ChangeSchemaType => change_schema_type(space: String, collection_path: String,
          column_name: String, new_type: PropertyType, conversion_strategy: Option<Value>,
          project_path: Option<String>)
          -> ChangeSchemaTypeResult, AppError; Space, Change; |p| space_address!(p, project);
        AssignUniqueId => assign_unique_id(space: String, file_path: String,
          project_path: Option<String>)
          -> Page, AppError; Space, Change; |p| space_address!(p, project);
        NormalizeUniqueIdCounter => normalize_unique_id_counter(space: String,
          collection_path: String, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        RenameSchemaColumn => rename_schema_column(space: String, collection_path: String,
          old_name: String, new_name: String, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        UpdateSchemaColumn => update_schema_column(space: String, collection_path: String,
          column_name: String, patch: Value, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        DeleteSchemaColumn => delete_schema_column(space: String, collection_path: String,
          column_name: String, delete_values: Option<bool>, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        AddOption => add_option(space: String, collection_path: String, column_name: String,
          option: PropertyOption, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Create; |p| space_address!(p, project);
        RenameOption => rename_option(space: String, collection_path: String, column_name: String,
          old_option_name: String, new_option_name: String, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        DeleteOption => delete_option(space: String, collection_path: String, column_name: String,
          option_name: String, delete_values: Option<bool>, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        UpdateOption => update_option(space: String, collection_path: String, column_name: String,
          option_name: String, option: Option<PropertyOption>, patch: Option<Value>,
          project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        PromoteOrphan => promote_orphan(space: String, collection_path: String, file_path: String,
          field: String, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        ClearFieldValues => clear_field_values(space: String, collection_path: String, field: String,
          project_path: Option<String>)
          -> (), AppError; Space, Change; |p| space_address!(p, project);
        ClearOptionValues => clear_option_values(space: String, collection_path: String,
          column_name: String, option_name: Option<String>, option_names: Option<Vec<String>>,
          project_path: Option<String>)
          -> (), AppError; Space, Change; |p| space_address!(p, project);
        ReplaceOptionValues => replace_option_values(space: String, collection_path: String,
          column_name: String, old_option_name: String, new_option_name: String,
          project_path: Option<String>)
          -> (), AppError; Space, Change; |p| space_address!(p, project);
        UpdateSystemFieldLabel => update_system_field_label(space: String, collection_path: String,
          field: String, label: Option<String>, project_path: Option<String>)
          -> CollectionSchema, AppError; Space, Change; |p| space_address!(p, project);
        GetCollectionSchema => get_collection_schema(space: String, collection_path: String)
          -> CollectionSchema, AppError; Space, Read; |p| space_address!(p);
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
