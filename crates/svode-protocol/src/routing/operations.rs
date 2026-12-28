//! Declarations for the Interface projection. Runtime bindings reference
//! these constants directly, so a missing declaration fails compilation.

use super::{Binding::*, Kind, OperationRouting, ProjectField::*, Scope, Target};
use crate::Capability;

macro_rules! routes {
    ($($capability:ident {
        $($name:ident: $scope:ident $kind:ident, $target:expr, $fields:expr $(, relative [$($relative:literal),+])? $(, also $other:ident)?;)*
    })*) => {
        $($(#[allow(non_upper_case_globals)]
        pub const $name: OperationRouting = OperationRouting {
            name: stringify!($name),
            capability: Capability::$capability,
            scope: Scope::$scope,
            kind: Kind::$kind,
            target: $target,
            channel_fields: $fields,
            channel_stream: { let fields: Option<&[(&str, super::Binding)]> = $fields; fields.is_none() },
            relative_fields: &[$($($relative),+)?],
            alternative: routes!(@also $($other)?),
        };)*)*
        pub const ALL: &[OperationRouting] = &[$($($name,)*)*];

        #[deny(unreachable_patterns)]
        pub fn lookup(name: &str) -> Option<OperationRouting> {
            match name {
                $($(stringify!($name) => Some($name),)*)*
                _ => None,
            }
        }
    };
    (@also $other:ident) => { Some(Capability::$other) };
    (@also) => { None };
}

routes! {
    Actors {
        actors_get_catalog: Space Read, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        actors_refresh_catalog: Space Read, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        actors_get_activity: Space Read, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        actors_preview_mutation: Space Read, Target::SpaceConfig("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        actors_apply_mutation: Space Change, Target::SpaceConfig("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        actors_get_mailmap_save_review: Space Read, Target::SpaceConfig("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        actors_save_mailmap: Space Change, Target::SpaceConfig("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        list_actors: Space Read, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        refresh_actors: Space Read, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        agent_actors_get: Space Read, Target::SpaceConfig("spacePath", UnlessStandalone), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        agent_actors_generate_id: Host Read, Target::Host, Some(&[]);
        agent_actors_preview_delete_references: Space Read, Target::SpaceConfig("ownerPath", Required), Some(&[("projectPath", ProjectPath), ("ownerPath", SpacePath)]);
        agent_actors_get_catalog_save_review: Space Read, Target::SpaceConfig("ownerPath", Required), Some(&[("projectPath", ProjectPath), ("ownerPath", SpacePath)]);
        agent_actors_save_catalog: Space Change, Target::SpaceConfig("ownerPath", Required), Some(&[("projectPath", ProjectPath), ("ownerPath", SpacePath)]);
        agent_actors_mutate: Space Change, Target::SpaceConfig("ownerPath", Required), Some(&[("projectPath", ProjectPath), ("ownerPath", SpacePath)]);
    }
    AgentContext {
        agent_context_get_items: Space Read, Target::SpaceConfig("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        agent_context_refresh_items: Space Read, Target::SpaceConfig("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        agent_context_list_skill_files: Host Read, Target::Host, Some(&[]);
        agent_context_read_skill_file: Host Read, Target::Host, Some(&[]);
    }
    AgentSessions {
        agent_runtime_enable_delegation: Host Subscription, Target::Host, Some(&[]);
        agent_runtime_subscribe: Host Subscription, Target::Host, None;
        agent_runtime_unsubscribe: Host Subscription, Target::Host, None;
        agent_runtime_detail: Project Read, Target::OptionalProject, Some(&[("projectPath", ProjectPath)]);
        agent_runtime_media: Project Read, Target::OptionalProject, Some(&[("projectPath", ProjectPath)]);
        agent_runtime_child_detail: Project Read, Target::OptionalProject, Some(&[("projectPath", ProjectPath)]);
        agent_runtime_child_media: Project Read, Target::OptionalProject, Some(&[("projectPath", ProjectPath)]);
        agent_runtime_child_cancel: Project Change, Target::OptionalProject, Some(&[("projectPath", ProjectPath)]);
        agent_runtime_fork_session: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        agent_runtime_queue: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        agent_runtime_queue_snapshot: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        agent_runtime_prompt: Project Create, Target::OptionalProject, Some(&[("projectPath", ProjectPath)]);
        agent_runtime_set_setting: Project Change, Target::OptionalProject, Some(&[("projectPath", ProjectPath)]);
        agent_runtime_cancel: Project Change, Target::OptionalProject, Some(&[("projectPath", ProjectPath)]);
        agent_runtime_answer: Project Change, Target::OptionalProject, Some(&[("projectPath", ProjectPath)]);
        agent_runtime_check: Host Read, Target::Host, Some(&[]);
        agent_runtime_hold_draft: Space Subscription, Target::AgentWorkdir, Some(&[("cwd", SpacePath), ("projectPath", ProjectPath)]);
        agent_runtime_last_declarations: Host Read, Target::Host, Some(&[]);
        agent_runtime_release_draft: Host Subscription, Target::Host, Some(&[]);
        agent_runtime_start_session: Space Create, Target::AgentWorkdir, Some(&[("cwd", SpacePath), ("projectPath", ProjectPath)]);
        agent_runtime_open_session: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        agent_runtime_release_session: Project Change, Target::OptionalProject, Some(&[("projectPath", ProjectPath)]);
        agent_sessions_reenter: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        terminal_register_agent_session: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        agent_sessions_list: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        agent_sessions_list_saved: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        agent_sessions_refresh: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        agent_sessions_hold_catalog: Host Subscription, Target::Host, Some(&[]);
        agent_sessions_raise_catalog: Host Subscription, Target::Host, Some(&[]);
        agent_sessions_release_catalog: Host Subscription, Target::Host, Some(&[]);
        agent_sessions_hot_status: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
    }
    AppManifest {
        app_manifest_metadata: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
    }
    AppProcess {
        app_process_open_host: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        app_process_status: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        app_local_view_prepare: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        app_local_view_status: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        app_local_view_control: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        app_process_control_host: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
    }
    AttachmentImport {
        attachments_import_prepare: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        attachments_import_file: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        attachments_import_cancel: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
    }
    Attachments {
        attachments_list: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
    }
    Collections {
        list_templates: Space Read, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        create_template: Space Create, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        delete_template: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        duplicate_template: Space Create, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        instantiate_template: Space Create, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        set_default_template: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        reorder_templates: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        add_view: Space Create, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        rename_view: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        update_view: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        delete_view: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        duplicate_view: Space Create, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        reorder_views: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        list_collection_view_items: Space Read, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        query_collection_items: Space Read, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        resolve_relation: Space Read, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        resolve_relations_batch: Space Read, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        query_relation_backlinks: Space Read, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        diagnose_two_way_relation: Space Read, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        repair_two_way_relation: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        list_collections: Space Read, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        add_schema_column: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        change_schema_type: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        assign_unique_id: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        normalize_unique_id_counter: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        rename_schema_column: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        update_schema_column: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        delete_schema_column: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        add_option: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        rename_option: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        delete_option: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        update_option: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        promote_orphan: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        clear_field_values: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        clear_option_values: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        replace_option_values: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        update_system_field_label: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        get_collection_schema: Space Read, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
    }
    ContentSource {
        content_source_native_path: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        content_source_issue: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        content_source_session_issue: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        content_source_session_html_preview: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        content_source_session_web_issue: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        content_source_session_web_raw: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        content_source_web_issue: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        content_source_web_resource: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        content_source_html_app_directory: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        content_source_validate: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        content_source_revoke: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
    }
    DeviceAgents {
        agent_setup_list: Host Read, Target::Host, Some(&[]);
        agent_setup_chat_agents: Host Read, Target::Host, Some(&[]);
        agent_default_get: Host Read, Target::Host, Some(&[]);
        agent_default_set: Host Change, Target::Host, Some(&[]);
        agent_setup_enable: Host Change, Target::Host, Some(&[]);
        agent_setup_disable: Host Change, Target::Host, Some(&[]);
        agent_setup_update_adapter: Host Change, Target::Host, Some(&[]);
        agent_setup_remove_adapter: Host Change, Target::Host, Some(&[]);
        agent_custom_list: Host Read, Target::Host, Some(&[]);
        agent_custom_add: Host Create, Target::Host, Some(&[]);
        agent_custom_update: Host Change, Target::Host, Some(&[]);
        agent_custom_remove: Host Change, Target::Host, Some(&[]);
        agent_custom_set_enabled: Host Change, Target::Host, Some(&[]);
        agent_custom_check: Host Change, Target::Host, Some(&[]);
        agent_adapters_list_identities: Host Read, Target::Host, Some(&[]);
    }
    RepositoryAccess {
        repository_access_get: Space Read, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        repository_access_verify: Space Change, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        repository_access_activate: Space Change, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
    }
    Git {
        subscribe_git_transfer: Project Subscription, Target::Project("projectPath"), None;
        unsubscribe_git_transfer: Project Subscription, Target::OptionalProject, None;
        git_check_availability: Host Read, Target::Host, Some(&[]);
        git_init_space: Space Create, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_get_remote: Space Read, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_set_remote: Space Change, Target::Space("spacePath", Optional), Some(&[("spacePath", SpacePath), ("projectPath", ProjectPath)]);
        git_push: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_status: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_auto_version: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_sync_preflight: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_fetch_status: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_commit_file: Space Change, Target::Space("spacePath", Optional), Some(&[("spacePath", SpacePath), ("projectPath", ProjectPath)]);
        git_commit_all: Space Change, Target::Space("spacePath", Optional), Some(&[("spacePath", SpacePath), ("projectPath", ProjectPath)]);
        git_commit_paths: Space Change, Target::Space("spacePath", Optional), Some(&[("spacePath", SpacePath), ("projectPath", ProjectPath)]);
        git_sync: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_sync_trigger: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_last_synced: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_uncommitted_groups: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_agent_rules: Host Read, Target::Host, Some(&[]);
        git_close_version_groups: Space Change, Target::SpaceSet, Some(&[("spacePaths", SpaceSet)]);
        git_publish_spaces: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        git_credential_plan_repository: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_credential_save_repository: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_credential_plan_child: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]), relative ["targetPath"];
        git_credential_save_child: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]), relative ["targetPath"];
        git_credential_check_repository: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_credential_check_child: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]), relative ["targetPath"];
        git_conflict_files: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_conflict_marker_size: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_resolve_continue: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_conflict_kinds: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_conflict_file: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_page_merge: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_compose_page_merge: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_page_conflict_bases: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_resolve_conflict_file: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_merge_service_files: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_merge_abort: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_operation_abort: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        get_space_git_type: Space Read, Target::SpaceConfig("spacePath", Required), Some(&[("spacePath", SpacePath), ("projectPath", ProjectPath)]);
        git_get_submodule_url: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        git_unpushed_commits: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_publish: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_get_user_policy: Space Read, Target::SpaceConfig("spacePath", Optional), Some(&[("spacePath", SpacePath), ("projectPath", ProjectPath)]);
        git_set_user_policy: Space Change, Target::SpaceConfig("spacePath", Optional), Some(&[("spacePath", SpacePath), ("projectPath", ProjectPath)]);
        git_publication_status: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_retry_parent: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath), ("expectedParent", ProjectPath)]);
        git_working_tree_item: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        git_inspection_stats: Space Read, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        get_git_identity: Host Read, Target::Host, Some(&[]);
        set_git_identity: Host Change, Target::Host, Some(&[]);
        get_repo_identity: Space Read, Target::Space("repoPath", Absent), Some(&[("repoPath", SpacePath)]);
        set_repo_identity: Space Change, Target::Space("repoPath", Absent), Some(&[("repoPath", SpacePath)]);
        get_project_fanout_preview: Project Read, Target::Project("rootPath"), Some(&[("rootPath", ProjectPath)]);
        set_project_identity: Project Change, Target::Project("rootPath"), Some(&[("rootPath", ProjectPath)]);
    }
    Index {
        reindex_space: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        reindex_project: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        search_project_pages_by_title: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        count_broken_links: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        get_knowledge_documents: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        search_project_files: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
    }
    Mcp {
        mcp_get_status: HostOrProject Change, Target::OptionalProject, Some(&[("projectPath", OptionalProjectPath)]);
        mcp_install_client: HostOrProject Change, Target::OptionalProject, Some(&[("projectPath", OptionalProjectPath)]);
        mcp_remove_client: HostOrProject Change, Target::OptionalProject, Some(&[("projectPath", OptionalProjectPath)]);
        mcp_remove_shared_skill: HostOrProject Change, Target::OptionalProject, Some(&[("projectPath", OptionalProjectPath)]);
        mcp_run_doctor: HostOrProject Read, Target::OptionalProject, Some(&[("projectPath", OptionalProjectPath)]);
    }
    Navigation {
        navigation_read: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        navigation_pin: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        navigation_keep: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        navigation_unpin: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        navigation_unkeep: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        navigation_forget: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        navigation_retitle: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        navigation_describe: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
    }
    NavigationExpansion {
        navigation_expanded_paths: Space Read, Target::SpaceConfig("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        navigation_save_expanded_paths: Space Change, Target::SpaceConfig("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
    }
    Pages {
        list_content_tree: Space Read, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        list_tree_children: Space Read, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        get_scope_owner_facts: Space Read, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        get_page_detail_state: Space Read, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        create_page: Space Create, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        create_collection: Space Create, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        create_folder: Space Create, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        read_page: Space Read, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        get_page_schema: Space Read, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        update_page_field: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        write_page_body: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        restore_page_file: Space Create, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        delete_content: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        rename_content: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        move_content: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        get_backlinks: Space Read, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        rebuild_backlinks: Space Change, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        validate_links: Space Read, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        convert_page_to_folder: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        convert_to_collection: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        convert_page_to_leaf: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        convert_bare_folder_to_collection: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        duplicate_page: Space Create, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        save_tree_order: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        resolve_doc_link: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        make_relative_link: Project Read, Target::DocumentPair, Some(&[]), relative ["sourceDocPath", "targetDocPath"];
        suggest_link_fix: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        watch_space: Space Subscription, Target::Space("space", Absent), Some(&[("space", SpacePath)]);
        unwatch_space: Space Subscription, Target::ReleaseSpace, Some(&[("space", SpacePath)]);
    }
    PersonalViewQuery {
        personal_view_read: Space Read, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
        personal_view_write: Space Change, Target::Space("space", Optional), Some(&[("space", SpacePath), ("projectPath", ProjectPath)]);
    }
    ProjectDetails {
        list_spaces: Project Read, Target::Project("spacePath"), Some(&[("spacePath", ProjectPath)]);
        get_space_config: Space Read, Target::SpaceConfig("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
    }
    ProjectProvisioning {
        create_project: Host Create, Target::Host, Some(&[]);
        project_clone: Host Create, Target::Host, Some(&[]);
        project_target_exists: Host Read, Target::Host, Some(&[]);
        git_credential_plan_clone: Host Read, Target::Host, Some(&[]);
        git_credential_save_clone: Host Change, Target::Host, Some(&[]);
        git_credential_check_clone: Host Read, Target::Host, Some(&[]);
    }
    ProjectRemoval {
        delete_project: Host Change, Target::Host, Some(&[]);
    }
    Routines {
        routines_resolve_launches: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        routines_read_history: Space Read, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        routines_stop_run: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        routines_get_automatic_consent: Space Read, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        routines_set_automatic_consent: Space Change, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        routines_acknowledge_storage_recovery: Space Change, Target::Space("spacePath", Absent), Some(&[("spacePath", SpacePath)]);
        routines_dispatch_manual: Space Create, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
    }
    RoutineDefinitions {
        routines_list: Space Read, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        routines_refresh: Space Read, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        routines_create: Space Create, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        routines_update: Space Change, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        routines_delete: Space Change, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
    }
    SessionAttachments {
        session_attachments_prepare: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        session_attachments_send: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        session_attachments_cancel: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        session_attachments_check: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        session_attachments_describe: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
    }
    Spaces {
        reorder_spaces: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        create_space: Project Create, Target::Project("parentPath"), Some(&[("parentPath", ProjectPath)]);
        delete_space: Project Change, Target::Project("parentPath"), Some(&[("parentPath", ProjectPath)]);
        register_cloned_space: Project Create, Target::Project("parentPath"), Some(&[("parentPath", ProjectPath)]);
        ensure_space_scaffold: Space Change, Target::SpaceConfig("spacePath", Required), Some(&[("spacePath", SpacePath), ("projectPath", ProjectPath)]);
        save_space_config: Space Change, Target::SpaceConfig("spacePath", Optional), Some(&[("spacePath", SpacePath), ("projectPath", ProjectPath)]);
        clone_missing_space: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        remove_missing_space: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        project_path_exists: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]), relative ["path"];
        project_path_kind: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]), relative ["path"];
        git_clone_space: Project Create, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]), relative ["targetPath"];
    }
    Storage {
        list_assets: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        get_assets_config: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        set_assets_strategy: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        count_local_files: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        has_s3_credentials: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        get_s3_bindings: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        check_s3_bindings: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        diagnose_lfs_remote: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        get_lfs_status: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        refresh_lfs_unsent: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        repair_lfs: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        diagnose_lfs_policy: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
    }
    Terminals {
        terminal_spawn: Space Create, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        terminal_spawn_session: Space Create, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
        terminal_list: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        terminal_subscribe: Project Subscription, Target::Project("projectPath"), None;
        terminal_unsubscribe: Project Subscription, Target::Project("projectPath"), None;
        terminal_takeover: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        terminal_write: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        terminal_resize: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        terminal_kill: Project Change, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        terminal_prepare_paths: Project Read, Target::Project("projectPath"), Some(&[("projectPath", ProjectPath)]);
        terminal_prepare_resource_paths: Space Read, Target::Space("spacePath", Required), Some(&[("projectPath", ProjectPath), ("spacePath", SpacePath)]);
    }
    Variables {
        get_app_variables: HostOrProject Read, Target::NestedProject, Some(&[("context.projectPath", ProjectPath), ("scope.projectPath", ProjectPath)]);
        get_secret_store: Host Read, Target::Host, Some(&[]);
        upsert_app_variable: HostOrProject Change, Target::NestedProject, Some(&[("input.scope.projectPath", ProjectPath)]);
        remove_app_variable: HostOrProject Change, Target::NestedProject, Some(&[("input.scope.projectPath", ProjectPath)]);
        recover_app_variables: HostOrProject Change, Target::NestedProject, Some(&[("scope.projectPath", ProjectPath)]);
        set_app_variable_binding: Project Change, Target::Project("input.context.projectPath"), Some(&[("input.context.projectPath", ProjectPath)]);
    }
    OwnerIdentity {
        confirm_owner_profile: Host Change, Target::Host, Some(&[]);
        update_owner_profile: Host Change, Target::Host, Some(&[]);
        read_owner_profile: Host Read, Target::Host, Some(&[]);
    }
    LocalProjectOpen {
        local_last_view: Host Read, Target::Host, Some(&[]);
        local_native_project_path: Host Read, Target::Host, Some(&[]);
        local_config_repair_read: Host Read, Target::Host, Some(&[]);
        local_set_last_view: Host Change, Target::Host, Some(&[]);
        local_config_repair_resolve: Host Change, Target::Host, Some(&[]);
        local_recheck_projects: Host Change, Target::Host, Some(&[]);
        local_project_open: Host Create, Target::Host, Some(&[]);
        open_project_folder: Host Create, Target::Host, Some(&[]);
        local_project_select: Host Create, Target::Host, Some(&[]);
    }
    ProjectCatalogue {
        list_projects: Host Read, Target::Host, Some(&[]);
        list_host_projects: Host Read, Target::Host, Some(&[]), also ProjectSelection;
        read_host_project_snapshot: Host Read, Target::Host, Some(&[]), also ProjectSelection;
    }
    ProjectSelection {
        select_host_project: Host Create, Target::Host, Some(&[]);
    }
    LocalMcpActiveContext {
        publish_local_mcp_active_context: Host Subscription, Target::Host, Some(&[]);
    }
    Lifecycle {
        runtime_lifecycle_status: Host Read, Target::Host, Some(&[]);
        runtime_lifecycle_stop: Host Change, Target::Host, Some(&[]);
    }
    LocalAutomationHold {
        runtime_local_automation_hold: Host Subscription, Target::Host, Some(&[]);
        runtime_local_automation_context: Host Read, Target::Host, Some(&[]);
    }
    LocalAgentSignIn {
        local_agent_sign_in_start: Host Change, Target::Host, Some(&[]);
        local_agent_sign_in_write: Host Change, Target::Host, Some(&[]);
        local_agent_sign_in_resize: Host Change, Target::Host, Some(&[]);
        local_agent_sign_in_close: Host Change, Target::Host, Some(&[]);
        local_agent_sign_in_paths: Host Read, Target::Host, Some(&[]);
        local_agent_sign_in_resources: Host Read, Target::Host, Some(&[]);
    }
}
