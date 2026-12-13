use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
    /// What a mutating tool changes in the project; empty for a read-only
    /// one and for a mutation that changes no Page, Collection or file.
    #[serde(skip)]
    pub changes: &'static [ChangedObject],
}

/// One page, Collection or file a mutating tool changes, as its arguments
/// and its result name it. Paths are relative to the Space the call's
/// `spaceId` selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangedObject {
    pub change: ObjectChange,
    /// The argument naming the object before the call.
    pub argument: Option<ObjectField>,
    /// The result field naming it after the call; it wins over the argument.
    pub result: Option<ObjectField>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectChange {
    Created,
    Modified,
    Deleted,
    Moved,
}

/// A JSON pointer to a path string; `file` names the file of the named
/// directory that changes, such as the README of a Collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectField {
    pub pointer: &'static str,
    pub file: Option<&'static str>,
}

impl ChangedObject {
    /// The object's path as the call's arguments name it.
    pub fn in_arguments(&self, arguments: &Value) -> Option<String> {
        named(self.argument?, arguments)
    }

    /// The object's path as the call's structured result names it.
    pub fn in_result(&self, result: &Value) -> Option<String> {
        named(self.result?, result)
    }
}

fn named(field: ObjectField, value: &Value) -> Option<String> {
    let path = value
        .pointer(field.pointer)?
        .as_str()?
        .trim_end_matches('/');
    match (path.is_empty(), field.file) {
        (true, None) => None,
        (true, Some(file)) => Some(file.to_string()),
        (false, None) => Some(path.to_string()),
        (false, Some(file)) => Some(format!("{path}/{file}")),
    }
}

/// What the tool `name` changes in the project: `None` for an unknown or a
/// read-only tool.
pub fn project_changes(name: &str) -> Option<&'static [ChangedObject]> {
    static CATALOG: OnceLock<Vec<ToolDefinition>> = OnceLock::new();
    CATALOG
        .get_or_init(definitions)
        .iter()
        .find(|definition| definition.name == name)
        .filter(|definition| annotations_are_mutating(definition.annotations.as_ref()))
        .map(|definition| definition.changes)
}

const fn at(pointer: &'static str) -> Option<ObjectField> {
    Some(ObjectField {
        pointer,
        file: None,
    })
}

const fn file_of(pointer: &'static str, file: &'static str) -> Option<ObjectField> {
    Some(ObjectField {
        pointer,
        file: Some(file),
    })
}

const fn object(
    change: ObjectChange,
    argument: Option<ObjectField>,
    result: Option<ObjectField>,
) -> ChangedObject {
    ChangedObject {
        change,
        argument,
        result,
    }
}

const COLLECTION_README: &str = "README.md";
const COLLECTION_SCHEMA: &str = "schema.yaml";
const SCHEMA_CHANGE: &[ChangedObject] = &[object(
    ObjectChange::Modified,
    file_of("/collectionPath", COLLECTION_SCHEMA),
    file_of("/collectionPath", COLLECTION_SCHEMA),
)];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

pub fn definitions() -> Vec<ToolDefinition> {
    vec![
        def(
            "get_project_info",
            "Return the active Svode project and capabilities.",
            obj(vec![]),
            read_only_ann(),
            None,
        ),
        def(
            "list_spaces",
            "List addressable MCP spaces in the active project, including the root project space. Use spaceId \"root\" for the root project; null in other tools means active/default space.",
            obj(vec![]),
            read_only_ann(),
            None,
        ),
        def(
            "list_pages",
            "List the canonical Page tree in a space, including structural folders and Collections needed to navigate Page locations. Space owner README content is not returned as a Page.",
            schema(
                &[
                    space_id(),
                    path_opt("path", "Optional repo-relative folder path to list."),
                    int_opt("limit"),
                    int_opt("offset"),
                ],
                &[],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "read_page",
            "Read a standalone Svode Page by repo-relative Markdown path. Returns sourceVersion, the token a later write_page of this Page requires. Collection items and owner README content use their canonical tools.",
            schema(
                &[
                    space_id(),
                    markdown_path_req("path", "Standalone Page path."),
                ],
                &["path"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "write_page",
            "Replace a standalone Page body; Svode preserves its metadata and validates the path. Pass sourceVersion from your last read of this source or from the previous write of it; a changed source fails with SOURCE_STALE (read again and reapply your change), SOURCE_BUSY means another Svode operation is writing (retry later). A path inside a registered child Space, addressed through the Space that registers it, fails with PATH_IN_OTHER_SPACE and writes nothing: run it in that Space. Returns the canonical path, changedPaths and the new sourceVersion. A title string also renames the Page like update_page_metadata and returns newPath; a missing or null title is body-only. With file access, edit the body below the frontmatter with your own tools instead; this tool is the path for clients without file access. For new local media, call import_asset first and insert its returned markdownUrl. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    markdown_path_req("path", "Existing standalone Page path."),
                    str_req("content"),
                    str_opt("title"),
                    source_version_req(),
                ],
                &["path", "content", "sourceVersion"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(const { &[object(ObjectChange::Modified, at("/path"), at("/path"))] }),
        def(
            "create_page",
            "Create one Svode Page with Desktop naming and allocation rules. parentPath is the containing directory (empty for the Space root). Schema-backed parents apply Collection defaults and validate initial properties. Leave template out to apply the immediate parent Collection's default, use {\"slug\":\"...\"} to select one of its templates, or {\"mode\":\"none\"} to create without a template. A missing default returns a warning and creates an ordinary item. A damaged template fails before creation. Template content and root fields are inherited unless explicitly supplied. An empty content string clears the root body. Null clears icon, description or cover. A new image cover must use cover.path from import_asset or an already-existing repository file. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    path_req(
                        "parentPath",
                        "Repo-relative parent directory; use an empty string for the Space root.",
                    ),
                    str_req("title"),
                    str_opt("content"),
                    str_opt("icon"),
                    str_opt("description"),
                    cover_opt("cover"),
                    fields_opt("properties"),
                    (
                        "template",
                        json!({
                            "type": "object",
                            "description": "Omit for the parent Collection's default. Select by slug or opt out with mode none.",
                            "oneOf": [
                                {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": { "slug": { "type": "string", "minLength": 1, "pattern": r"^[^./\\:\u0000][^/\\:\u0000]*$" } },
                                    "required": ["slug"]
                                },
                                {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": { "mode": { "type": "string", "const": "none" } },
                                    "required": ["mode"]
                                }
                            ]
                        }),
                    ),
                ],
                &["parentPath", "title"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Created, None, at("/path"))] }),
        def(
            "update_page_metadata",
            "Update standalone Page metadata: title, icon, description, and cover. A new title is how to rename a Page: Svode renames its file, or its directory for a directory-backed Page, rewrites links to it (including link text that followed the old name), relations, and sidebar order, and returns the actual path in page.path with changedPaths. When the new name is taken, the title is saved and the filename kept with warning filename_rename_collision; when a relation schema or another repository blocks the rename, the title is saved with warning filename_rename_deferred: fix the cause, then save the same title again to rename. For a new local image cover, call import_asset first and pass its returned coverPath as cover.path; an existing repository file is also allowed. Does not change body and does not autocommit.",
            schema(
                &[
                    space_id(),
                    markdown_path_req("path", "Standalone Page path."),
                    str_opt("title"),
                    str_opt("icon"),
                    str_opt("description"),
                    cover_opt("cover"),
                ],
                &["path"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(const { &[object(ObjectChange::Modified, at("/path"), at("/page/path"))] }),
        def(
            "delete_page",
            "Delete one standalone Page through Svode's managed delete/index/backlink flow. Does not accept Collection items or owner README content and does not autocommit.",
            schema(
                &[
                    space_id(),
                    markdown_path_req("path", "Standalone Page path."),
                ],
                &["path"],
            ),
            write_ann(true, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Deleted, at("/path"), None)] }),
        def(
            "read_space_readme",
            "Read the selected Project/Space owner's README content without classifying it as a Page. Returns sourceVersion, the token a later write_space_readme requires.",
            schema(&[space_id()], &[]),
            read_only_ann(),
            None,
        ),
        def(
            "write_space_readme",
            "Replace the selected Project/Space owner's README body; a title string also saves the README title, which never renames the Space or its directory. Pass sourceVersion from your last read of this source or from the previous write of it; a changed source fails with SOURCE_STALE (read again and reapply your change), SOURCE_BUSY means another Svode operation is writing (retry later). Returns the canonical path, changedPaths and the new sourceVersion. With file access, edit the body below the frontmatter with your own tools instead; this tool is the path for clients without file access. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    str_req("content"),
                    str_opt("title"),
                    source_version_req(),
                ],
                &["content", "sourceVersion"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(const { &[object(ObjectChange::Modified, None, at("/path"))] }),
        def(
            "update_space_metadata",
            "Update the selected Project/Space owner's README metadata without classifying it as a Page. A title change never renames the Space or its directory. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    str_opt("title"),
                    str_opt("icon"),
                    str_opt("description"),
                    cover_opt("cover"),
                ],
                &[],
            ),
            write_ann(false, None),
            None,
        )
        .changing(const { &[object(ObjectChange::Modified, None, at("/spaceReadme/path"))] }),
        def(
            "read_collection_readme",
            "Read one Collection owner's README content without classifying it as a Page or Collection item. Returns sourceVersion, the token a later write_collection_readme requires.",
            schema(
                &[space_id(), collection_path_req("collectionPath")],
                &["collectionPath"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "write_collection_readme",
            "Replace one Collection owner's README body. A title string also renames the Collection like update_collection_metadata and returns newPath and collectionPath; a missing or null title is body-only. Pass sourceVersion from your last read of this source or from the previous write of it; a changed source fails with SOURCE_STALE (read again and reapply your change), SOURCE_BUSY means another Svode operation is writing (retry later). A path inside a registered child Space, addressed through the Space that registers it, fails with PATH_IN_OTHER_SPACE and writes nothing: run it in that Space. Returns the canonical path, changedPaths and the new sourceVersion. With file access, edit the body below the frontmatter with your own tools instead; this tool is the path for clients without file access. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    collection_path_req("collectionPath"),
                    str_req("content"),
                    str_opt("title"),
                    source_version_req(),
                ],
                &["collectionPath", "content", "sourceVersion"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(const { &[object(ObjectChange::Modified, file_of("/collectionPath", COLLECTION_README), at("/path"))] }),
        def(
            "update_collection_metadata",
            "Update one Collection owner's README metadata without classifying it as a Page or Collection item. A new title is how to rename a Collection with a README: Svode renames its directory, rewrites links to it and its items (including link text that followed the old name), relations and relation schemas that target it, and sidebar order, and returns the actual collectionPath with changedPaths. When the new name is taken, the title is saved and the filename kept with warning filename_rename_collision; when a relation schema or another repository blocks the rename, the title is saved with warning filename_rename_deferred: fix the cause, then save the same title again to rename. A Collection without a README has no title and is refused with FILE_NOT_FOUND: rename it by path with rename_content. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    collection_path_req("collectionPath"),
                    str_opt("title"),
                    str_opt("icon"),
                    str_opt("description"),
                    cover_opt("cover"),
                ],
                &["collectionPath"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(const { &[object(ObjectChange::Modified, file_of("/collectionPath", COLLECTION_README), file_of("/collectionPath", COLLECTION_README))] }),
        def(
            "import_asset",
            "Copy one supported local regular file next to existing Markdown content owned by a Page, Collection item, Space, or Collection. A leaf Page is converted through Svode's managed Page transition before the colocated copy. Use returned canonical contentPath, attachmentPath, markdownUrl, and coverPath; the tool does not change body/cover, move the source file, or autocommit.",
            schema(
                &[
                    space_id(),
                    markdown_path_req(
                        "contentPath",
                        "Existing Page, Collection item, Space README, or Collection README that owns the import context.",
                    ),
                    source_file_path_req(),
                    str_opt("fileName"),
                ],
                &["contentPath", "sourcePath"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Created, None, at("/attachmentPath"))] }),
        def(
            "create_collection",
            "Create a Svode collection: a directory with README.md identity plus schema.yaml. Use for structured data, tables, boards, calendars, CRM, OKRs, tasks, backlog, inventories, and repeated records. A new image cover must use cover.path from import_asset or an already-existing repository file; binary attachments are not collection records. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    path_req(
                        "parentPath",
                        "Repo-relative parent directory or Page path. Use an empty string for the Space root; a leaf parent Page is materialized in the same action.",
                    ),
                    str_req("title"),
                    str_opt("icon"),
                    str_opt("description"),
                    cover_opt("cover"),
                    str_opt("body"),
                    columns_opt("columns"),
                    views_opt("views"),
                ],
                &["parentPath", "title"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Created, None, file_of("/collectionPath", COLLECTION_README))] }),
        def(
            "convert_to_collection",
            "Convert an existing leaf Page, directory-backed Page, or bare folder into a Svode Collection in place through Svode's managed structural backend. This preserves source body/frontmatter, rewrites managed links, refreshes indexes/tree, returns oldPath, collectionPath, readmePath, schemaPath and touched paths, and does not autocommit.",
            schema(
                &[
                    space_id(),
                    path_req(
                        "path",
                        "Existing leaf Page path, directory-backed Page path, or bare folder path. A leaf foo.md becomes foo/README.md; an existing Collection README.md is rejected.",
                    ),
                ],
                &["path"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(const { &[object(ObjectChange::Moved, at("/path"), at("/readmePath"))] }),
        def(
            "search_pages",
            "Search indexed Pages with FTS snippets. Space and Collection owner README content is excluded.",
            schema(
                &[
                    space_id(),
                    str_req("query"),
                    int_opt("limit"),
                    int_opt("offset"),
                ],
                &["query"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "search_knowledge",
            "Search the prepared Svode Knowledge projection. Defaults to the frozen caller Space; use scope project only for explicit cross-Space discovery.",
            schema(
                &[
                    knowledge_scope(),
                    space_id(),
                    str_req("query"),
                    bounded_int_opt("limit", 1, 50),
                    knowledge_kinds_opt("nodeKinds"),
                ],
                &["query"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "get_knowledge_node",
            "Return one Knowledge node with its bounded summary, public source pointer, freshness, and provenance.",
            schema(
                &[knowledge_scope(), space_id(), str_req("nodeId")],
                &["nodeId"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "get_knowledge_neighbors",
            "Return only direct explicit Knowledge neighbors of one node, with bounded filters and limit. This tool never performs multi-hop traversal.",
            schema(
                &[
                    knowledge_scope(),
                    space_id(),
                    str_req("nodeId"),
                    bounded_int_opt("limit", 1, 100),
                    knowledge_edge_kinds_opt(),
                ],
                &["nodeId"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "get_related_context",
            "Assemble a compact Knowledge context pack from relevant fragments and their direct explicit neighbors under a hard UTF-8 text budget.",
            schema(
                &[
                    knowledge_scope(),
                    space_id(),
                    str_req("query"),
                    bounded_int_opt("limit", 1, 20),
                    bounded_int_opt("textBudget", 1, 16_000),
                    knowledge_kinds_opt("nodeKinds"),
                ],
                &["query"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "get_knowledge_status",
            "Return per-scope prepared Knowledge counts, freshness, truncation, and skipped or failed pool diagnostics without rebuilding indexes.",
            schema(&[knowledge_scope(), space_id()], &[]),
            read_only_ann(),
            None,
        ),
        def(
            "list_routines",
            "List bounded Routine summaries for one explicit project, Space, or Collection owner. Call list_spaces first and list_collections before targeting a Collection. The result includes invalid definitions and exact-owner device authority evidence but never the Markdown body.",
            schema(
                &[
                    routine_space_id(),
                    routine_collection_path_opt(),
                    bounded_int_opt("limit", 1, 200),
                    int_opt("offset"),
                ],
                &["spaceId"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "get_routine",
            "Read one normalized Routine definition and diagnostics inside an explicit project, Space, or Collection owner. Discover the owner with list_spaces/list_collections and the routineId with list_routines.",
            schema(
                &[
                    routine_space_id(),
                    routine_collection_path_opt(),
                    str_req("routineId"),
                ],
                &["spaceId", "routineId"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "create_routine",
            "Create one valid owner-local Routine through Svode's managed allocator. Pass a complete definition; an enabled schedule/event additionally requires confirmAutomaticExecution=true. Returns the canonical path, fingerprints, detail, and changedPaths. Does not change device authority and does not autocommit.",
            schema(
                &[
                    routine_space_id(),
                    routine_collection_path_opt(),
                    routine_definition_req(),
                    confirm_automatic_execution_opt(),
                ],
                &["spaceId", "definition"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Created, None, at("/path"))] }),
        def(
            "update_routine",
            "Atomically replace one owner-local Routine through Svode's managed validation and fingerprint CAS. Read it first and pass its routineId and fingerprint. An enabled schedule/event additionally requires confirmAutomaticExecution=true. Preserves portable identity, materializes a readable filename from name when collision-free, does not change device authority, and does not autocommit.",
            schema(
                &[
                    routine_space_id(),
                    routine_collection_path_opt(),
                    str_req("routineId"),
                    expected_routine_fingerprint_req(),
                    routine_definition_req(),
                    confirm_automatic_execution_opt(),
                ],
                &["spaceId", "routineId", "expectedFingerprint", "definition"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Modified, None, at("/path"))] }),
        def(
            "delete_routine",
            "Delete one exact owner-local Routine definition through fingerprint CAS. Read it first and pass its routineId and fingerprint. Does not delete run/session history, cancel an active run, or autocommit.",
            schema(
                &[
                    routine_space_id(),
                    routine_collection_path_opt(),
                    str_req("routineId"),
                    expected_routine_fingerprint_req(),
                ],
                &["spaceId", "routineId", "expectedFingerprint"],
            ),
            write_ann(true, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Deleted, None, at("/path"))] }),
        def(
            "run_routine",
            "Explicitly launch one exact manual or schedule Routine after rechecking its fingerprint, owner repository, Agent Actor, approval readiness, and one-active-run policy. Event Routines are blocked. Returns launch/session identity immediately, never waits for completion, never changes automatic authority or schedule checkpoints, and never autocommits.",
            schema(
                &[
                    routine_space_id(),
                    routine_collection_path_opt(),
                    str_req("routineId"),
                    expected_routine_fingerprint_req(),
                ],
                &["spaceId", "routineId", "expectedFingerprint"],
            ),
            routine_run_ann(),
            None,
        ),
        def(
            "get_app_status",
            "Read the process state of one App, served only through the running Svode desktop app for a project open in its window or the exact retained running App of a closed window: state (not_running, setup, starting, waiting_for_url, ready, external, failed, exited, stopped; no_process for static and url Apps), failure reason, declared URL and whether it answers, manifest diagnostics, the bounded stdout/stderr tail of the last setup/start and the Variable names app.yaml references. Read-only: it never launches the App, resolves Variables or reads Secrets.",
            schema(&[space_id(), app_owner_path_req()], &["ownerPath"]),
            read_only_ann(),
            None,
        ),
        def(
            "control_app",
            "Start, restart, stop or rerun setup of one process App, served only through the running Svode desktop app for a project open in its window or the exact retained running App of a closed window. It acts on the same process as the App surface with the same launch steps: Variables, setup reuse, waiting for the declared URL. start returns a starting or ready process without restarting it; restart starts anew reusing setup; rerun_setup starts anew repeating setup; stop stops only the process Svode manages and leaves an external service running. Waits a bounded time for the launch to settle and returns the get_app_status result; a failed launch returns APP_LAUNCH_FAILED with that status and its logs, blocking Variables return APP_VARIABLES_BLOCKED with names only.",
            schema(
                &[
                    space_id(),
                    app_owner_path_req(),
                    (
                        "action",
                        json!({ "type": "string", "enum": ["start", "restart", "stop", "rerun_setup"] }),
                    ),
                ],
                &["ownerPath", "action"],
            ),
            app_control_ann(),
            None,
        ),
        def(
            "list_collections",
            "List collections in a space.",
            schema(&[space_id()], &[]),
            read_only_ann(),
            None,
        ),
        def(
            "get_collection_schema",
            "Read a collection schema including sensitivity metadata. Call this before changing columns, views, filters, sort, or field values. A newer_svode object lists properties and views that a newer Svode version set: they and unknown keys and values stay as written; do not change these properties or views, write their values, or filter and sort by them.",
            schema(
                &[space_id(), collection_path_req("collectionPath")],
                &["collectionPath"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "list_collection_templates",
            "List the saved templates of one Collection in Desktop order. Returns each template's slug, title, kind (leaf, folder, nested_collection), icon and isDefault. No item is marked as default when the configured template is missing. A nested Collection has its own templates.",
            schema(
                &[space_id(), collection_path_req("collectionPath")],
                &["collectionPath"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "create_collection_template",
            "Create a reusable entry template in an existing Collection. The head can be filled with Markdown, icon, description, cover, and editable properties. Initial values override Collection defaults. Returns the allocated slug and the Space-relative head path. Does not create an item, change the default template, or autocommit.",
            schema(
                &[
                    space_id(),
                    collection_path_req("collectionPath"),
                    str_req("title"),
                    ("kind", json!({ "type": "string", "enum": ["leaf", "folder", "nested_collection"] })),
                    str_opt("content"),
                    str_opt("icon"),
                    str_opt("description"),
                    cover_opt("cover"),
                    fields_opt("properties"),
                ],
                &["collectionPath", "title", "kind"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Created, None, at("/path"))] }),
        def(
            "query_collection_items",
            "Query items from an existing Collection. Use list_collections first if you are unsure whether a Collection exists. Relation field values are Collection item path refs, not row IDs.",
            schema(
                &[
                    space_id(),
                    collection_path_req("collectionPath"),
                    filters_opt("filters"),
                    sort_opt("sort"),
                    int_opt("limit"),
                    int_opt("offset"),
                ],
                &["collectionPath"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "read_collection_item",
            "Read one item inside a schema-backed Collection by its Markdown path. Returns sourceVersion, the token a later update_collection_item_body of this item requires.",
            schema(
                &[
                    space_id(),
                    markdown_path_req("path", "Collection item path."),
                ],
                &["path"],
            ),
            read_only_ann(),
            None,
        ),
        def(
            "update_collection_item_fields",
            "Atomically update system and custom fields for one Collection item. title is how to rename the item: Svode renames its file, rewrites links to it (including link text that followed the old name), relations, and sidebar order in the same rollback, and returns the actual path in item.path with changedPaths; when the new name is taken, the title is saved and the filename kept with warning filename_rename_collision in item.warnings; when a relation schema or another repository blocks the rename, the title is saved with warning filename_rename_deferred: fix the cause, then save the same title again to rename. icon, description, cover, and custom fields use Desktop validation. created, updated, and unique_id are read-only. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    markdown_path_req("path", "Collection item path."),
                    fields_req("fields"),
                ],
                &["path", "fields"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(const { &[object(ObjectChange::Modified, at("/path"), at("/item/path"))] }),
        def(
            "update_collection_item_body",
            "Replace one Collection item's body; its fields stay unchanged. Pass sourceVersion from your last read of this source or from the previous write of it; a changed source fails with SOURCE_STALE (read again and reapply your change), SOURCE_BUSY means another Svode operation is writing (retry later). A path inside a registered child Space, addressed through the Space that registers it, fails with PATH_IN_OTHER_SPACE and writes nothing: run it in that Space. Returns the canonical path, changedPaths and the new sourceVersion. With file access, edit the body below the frontmatter with your own tools instead; this tool is the path for clients without file access. For new local media, call import_asset first and insert its returned markdownUrl. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    markdown_path_req("path", "Collection item path."),
                    str_req("body"),
                    source_version_req(),
                ],
                &["path", "body", "sourceVersion"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(const { &[object(ObjectChange::Modified, at("/path"), at("/path"))] }),
        def(
            "update_collection_item_metadata",
            "Update one Collection item's title, icon, description, or cover. A new title is how to rename a Collection item: Svode renames its file, rewrites links to it (including link text that followed the old name), relations, and sidebar order, and returns the actual path in item.path with changedPaths. When the new name is taken, the title is saved and the filename kept with warning filename_rename_collision; when a relation schema or another repository blocks the rename, the title is saved with warning filename_rename_deferred: fix the cause, then save the same title again to rename. Does not change its body or custom fields and does not autocommit.",
            schema(
                &[
                    space_id(),
                    markdown_path_req("path", "Collection item path."),
                    str_opt("title"),
                    str_opt("icon"),
                    str_opt("description"),
                    cover_opt("cover"),
                ],
                &["path"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(const { &[object(ObjectChange::Modified, at("/path"), at("/item/path"))] }),
        def(
            "delete_collection_item",
            "Delete one Collection item through Svode's managed delete/index/backlink flow. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    markdown_path_req("path", "Collection item path to delete."),
                ],
                &["path"],
            ),
            write_ann(true, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Deleted, at("/path"), None)] }),
        def(
            "delete_collection",
            "Delete one Collection owner and its owned content through Svode's managed delete/index/backlink flow. Does not autocommit.",
            schema(
                &[space_id(), collection_path_req("collectionPath")],
                &["collectionPath"],
            ),
            write_ann(true, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Deleted, file_of("/collectionPath", COLLECTION_README), None)] }),
        def(
            "rename_content",
            "Rename a folder without a title in its current parent through Svode's managed structural backend; a Collection without a README has no title and is renamed this way too. A Page, Collection item, or Collection with a README is named by its title: rename_content refuses it with TITLE_RENAME_REQUIRED and changes nothing; to rename one, change its title with update_page_metadata, update_collection_item_metadata, update_collection_item_fields, or update_collection_metadata instead. A file, a child Space directory, or a system or hidden path (such as .assets) is refused with UNSUPPORTED_RENAME_TARGET, and a new name that a registered child Space owns with PATH_IN_OTHER_SPACE. A sibling with the same name ignoring case and Unicode normalization fails with FILE_ALREADY_EXISTS; a case-only rename of the folder itself is allowed. To change parent, use move_content. This rewrites managed relations (for a Collection also the relation schemas that target it), backlinks, sidebar order, and indexes; it returns all changed paths and does not autocommit. If any step fails, the rename restores every touched file and returns the error, so a failed rename changes nothing.",
            schema(
                &[
                    space_id(),
                    path_req(
                        "from",
                        "Existing repo-relative Page, folder, or Collection path.",
                    ),
                    path_req("to", "New repo-relative Page, folder, or Collection path."),
                ],
                &["from", "to"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Moved, at("/to"), at("/newPath"))] }),
        def(
            "move_content",
            "Move a Page, folder, or Collection under a new parent through Svode's managed structural backend. toParent is a folder, Collection, or folder Page (its directory or its README.md), a leaf Page, or an empty string for the space root. A leaf Page parent first becomes a folder Page `<name>/README.md`, with its links and relations rewritten and its place in the order kept; a folder Page the move leaves holding nothing but its README.md becomes a leaf again. convertedParents lists these conversions as oldPath/newPath (empty without one), and their paths are part of changedPaths. A missing parent fails with FILE_NOT_FOUND and no folder is created; a file that is not a Markdown Page, the moved content itself, or a path inside it fails with UNSUPPORTED_MOVE_PARENT; a taken name fails with FILE_ALREADY_EXISTS; a source or parent inside a registered child Space, addressed through the Space that registers it, fails with PATH_IN_OTHER_SPACE (run the move in that Space). This rewrites managed relations, backlinks, sidebar order, and indexes; it returns all changed paths and does not autocommit. If any step fails, the move restores every touched file and returns the error, so a failed move changes nothing; PAGE_WRITE_RECOVERY_FAILED names the paths that could not be restored.",
            schema(
                &[
                    space_id(),
                    path_req(
                        "from",
                        "Existing repo-relative Page, folder, or Collection path.",
                    ),
                    path_req(
                        "toParent",
                        "Destination parent: a folder, Collection, folder Page or its README.md, or a leaf Page, which becomes a folder Page; use an empty string for the space root.",
                    ),
                ],
                &["from", "toParent"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Moved, at("/from"), at("/newPath"))] }),
        def(
            "reorder_content",
            "Set the complete semantic order of direct Page, folder, and Collection children under one parent. Use list_pages before and after to discover and verify child paths. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    path_req(
                        "parentPath",
                        "Parent folder path; use an empty string for the space root.",
                    ),
                    str_array_req(
                        "orderedChildren",
                        "Complete ordered list of direct semantic child paths from list_pages. Directory-backed Page and Collection identities use their README.md paths.",
                    ),
                ],
                &["parentPath", "orderedChildren"],
            ),
            write_ann(false, None),
            None,
        ),
        def(
            "reorder_spaces",
            "Set the complete order of child spaces in the root project. Do not include the pinned root space id \"root\". Does not autocommit.",
            schema(
                &[str_array_req(
                    "orderedSpaceIds",
                    "Complete ordered list of current child space ids from list_spaces; omit root.",
                )],
                &["orderedSpaceIds"],
            ),
            write_ann(false, None),
            None,
        ),
        def(
            "create_space",
            "Create a child Space of the root project, with the same scaffold, Git effects and storage defaults as Svode Desktop: inline is a folder in the project repository, independent a separate repository (for example for personal or client data), submodule a separate repository registered in the project history. It never creates a Space inside a child Space. The folder must not exist yet; a taken folder fails with FILE_ALREADY_EXISTS, a folder that is not one segment of ASCII letters, digits, '-' and '_' with INVALID_PATH, independent or submodule without Git with GIT_NOT_FOUND. Every affected repository is authorized before the first write, and a failure removes what the call created. Does not commit or sync: the result names per repository who commits the creation, Svode Desktop by the user's structural commit setting or a manual commit, and where remote, storage and commit settings change (Svode Desktop Settings). Returns the Space, repositories, storage and changedPaths relative to the project.",
            schema(
                &[
                    (
                        "name",
                        json!({ "type": "string", "description": "Space name, also the title of its README." }),
                    ),
                    (
                        "folder",
                        json!({ "type": "string", "description": "New folder in the project root: one segment of ASCII letters, digits, '-' and '_'." }),
                    ),
                    (
                        "gitType",
                        json!({
                            "type": "string",
                            "enum": ["inline", "independent", "submodule"],
                            "description": "inline (default): a folder in the project repository; independent: its own repository; submodule: its own repository registered as a submodule of the project."
                        }),
                    ),
                    str_opt("icon"),
                    str_opt("description"),
                ],
                &["name", "folder"],
            ),
            write_ann(false, Some(false)),
            None,
        ),
        def(
            "create_project",
            "Create a new Svode project in a folder outside any project: a new folder, or an existing one without .svode/config.json, including a Git repository (for example the user's own code repository), with the same scaffold, Git effects and storage defaults as Svode Desktop. On a protected server the folder must also have no prior Svode registration, .svode directory or other Svode management records. A folder without Git gets a new repository when Git is found; an existing repository gets no git init, and with a remote needs write access already verified on this device (REPOSITORY_ACCESS_DENIED with the next step otherwise). The project is registered in the project list of this device, so Svode Desktop shows it on Home. Needs no open project. The path must be absolute (INVALID_PATH otherwise); a folder that already holds a project fails with PROJECT_ALREADY_EXISTS, a folder inside another Svode project with PROJECT_NESTED, naming that project: create a Space there with create_space instead. A failure removes what the call created. Does not commit or sync: a new project commits manually until its commit settings change in Svode Desktop. Returns the project (id, name, path), registration, repositories with upstream, storage, session (whether the next calls of this session address the new project, or how to reach it otherwise), settings and changedPaths relative to the project.",
            schema(
                &[
                    (
                        "path",
                        json!({ "type": "string", "description": "Absolute path of the project folder; created when missing. Prefer the directory of this session." }),
                    ),
                    (
                        "name",
                        json!({ "type": "string", "description": "Project name, also the title of its README; the folder name when absent." }),
                    ),
                    str_opt("icon"),
                    str_opt("description"),
                ],
                &["path"],
            ),
            write_ann(false, Some(false)),
            None,
        ),
        def(
            "convert_page_to_leaf",
            "Convert a supported directory-backed Page at README.md into a leaf Page through Svode's managed structural backend. This is not a Collection demotion tool. Returns changed paths and does not autocommit.",
            schema(
                &[
                    space_id(),
                    markdown_path_req("path", "Directory-backed Page README.md path."),
                ],
                &["path"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(const { &[object(ObjectChange::Moved, at("/path"), at("/newPath"))] }),
        def(
            "validate_collection_integrity",
            "Read-only check for Collection relation targets, stored Collection item references, unique_id numbers held by more than one item (UNIQUE_ID_DUPLICATE with relatedPath), and stale sidebar order refs after structural files changed outside Svode. Omit collectionPath to validate every Collection in the selected space.",
            schema(&[space_id(), collection_path_opt("collectionPath")], &[]),
            read_only_ann(),
            None,
        ),
        def(
            "add_collection_column",
            "Add a schema column to an existing collection. Read get_collection_schema first. For boolean completion/confirmation fields use display checkbox; for maintained enabled/active fields use display switch; omit display when intent is ambiguous to use checkbox. actor values are canonical emails; status is workflow state; unique_id is read-only after materialization. A Collection inside a registered child Space, addressed through the Space that registers it, fails with PATH_IN_OTHER_SPACE and changes nothing: run it in that Space. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    collection_path_req("collectionPath"),
                    column_req("column"),
                ],
                &["collectionPath", "column"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(SCHEMA_CHANGE),
        def(
            "update_collection_column",
            "Patch configurable settings of an existing collection column, such as options, display, color, sensitivity, relation, date settings, or status groups. Read get_collection_schema first and preserve the current boolean display unless the user explicitly asks to change its presentation. For new fields prefer add_collection_column. A Collection inside a registered child Space, addressed through the Space that registers it, fails with PATH_IN_OTHER_SPACE and changes nothing: run it in that Space. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    collection_path_req("collectionPath"),
                    str_req("columnName"),
                    column_patch_req("patch"),
                ],
                &["collectionPath", "columnName", "patch"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(SCHEMA_CHANGE),
        def(
            "delete_collection_column",
            "Delete a Collection column. Set deleteValues true only when stored values should also be removed from Collection items. A Collection inside a registered child Space, addressed through the Space that registers it, fails with PATH_IN_OTHER_SPACE and changes nothing: run it in that Space. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    collection_path_req("collectionPath"),
                    str_req("columnName"),
                    bool_opt("deleteValues"),
                ],
                &["collectionPath", "columnName"],
            ),
            write_ann(true, Some(false)),
            None,
        )
        .changing(SCHEMA_CHANGE),
        def(
            "add_collection_view",
            "Add a table, board, calendar, list, or gallery view to an existing collection schema. Calendar requires date_field. Board group_by should be status, select, or single actor. Gallery uses card_cover. A Collection inside a registered child Space, addressed through the Space that registers it, fails with PATH_IN_OTHER_SPACE and changes nothing: run it in that Space. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    collection_path_req("collectionPath"),
                    view_req("view"),
                    int_opt("position"),
                ],
                &["collectionPath", "view"],
            ),
            write_ann(false, Some(false)),
            None,
        )
        .changing(SCHEMA_CHANGE),
        def(
            "update_collection_view",
            "Patch an existing collection view: filters, sort, visible_fields, card_fields, group_by, date_field, gallery cover settings, and related view settings. A Collection inside a registered child Space, addressed through the Space that registers it, fails with PATH_IN_OTHER_SPACE and changes nothing: run it in that Space. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    collection_path_req("collectionPath"),
                    str_req("viewName"),
                    view_patch_req("patch"),
                ],
                &["collectionPath", "viewName", "patch"],
            ),
            write_ann(false, None),
            None,
        )
        .changing(SCHEMA_CHANGE),
        def(
            "delete_collection_view",
            "Delete a named collection view. Collection README content belongs to the separate Readme scope surface and is not a schema view. A Collection inside a registered child Space, addressed through the Space that registers it, fails with PATH_IN_OTHER_SPACE and changes nothing: run it in that Space. Does not autocommit.",
            schema(
                &[
                    space_id(),
                    collection_path_req("collectionPath"),
                    str_req("viewName"),
                ],
                &["collectionPath", "viewName"],
            ),
            write_ann(true, Some(false)),
            None,
        )
        .changing(SCHEMA_CHANGE),
        def(
            "list_actors",
            "Return read-only actor candidates from the Git-backed actor catalog. Use before writing actor fields; actor values are canonical email strings.",
            schema(
                &[
                    space_id(),
                    bool_opt_desc(
                        "allTime",
                        "When true, scan all Git history instead of the recent catalog window.",
                    ),
                ],
                &[],
            ),
            read_only_ann(),
            Some(list_actors_output_schema()),
        ),
        def(
            "list_agent_actors",
            "Return the Agent Actors of one explicit Space: exactly the agents a Routine of that Space or of its Collections may name as action.executor. Each agent has its reference (the agent:<ulid> executor value), name, description, ownerSpaceId (the Space itself, or \"root\" for an agent a child Space inherits) and its one binding: kind agent with the agent id and the values of its settings in the agent's own terms (a setting it leaves out runs with the agent's native default), or kind participant, which runs on each device with that device's default agent. Read-only; it returns no device-local approval mode, default agent, readiness or device paths. diagnostics report a catalog that cannot be read (catalog_unavailable) and an id defined by both the Space and root (ambiguous_actor_id, left out of agents): an empty agents list with diagnostics does not mean the Space has no agents.",
            schema(&[agent_actors_space_id()], &["spaceId"]),
            read_only_ann(),
            Some(list_agent_actors_output_schema()),
        ),
        def(
            "get_git_status",
            "Return read-only Git status for the active/default or selected space. This is only for review/reporting pending changes; Svode app owns commit/sync/autocommit flows. files lists at most 20000 changed paths, conflicts first; totalFiles counts every changed path and omittedFiles the paths left out of files, while hasStaged, hasUnstaged and hasConflicts cover every path. Git gets 30 seconds to return the status; past that the call fails with GIT_COMMAND_FAILED naming the repository.",
            schema(&[space_id()], &[]),
            read_only_ann(),
            None,
        ),
        def(
            "validate_app_manifest",
            "Validate an exact UTF-8 app.yaml candidate with the same safe parser used by the Svode App host. Read-only: does not write files, launch a runtime, or read Variable/Secret values.",
            schema(
                &[(
                    "yaml",
                    json!({
                        "type": "string",
                        "maxLength": 65536,
                        "description": "Complete app.yaml candidate as UTF-8 text."
                    }),
                )],
                &["yaml"],
            ),
            read_only_ann(),
            Some(validate_app_manifest_output_schema()),
        ),
        def(
            "list_apps",
            "List the Apps of a Space: every directory owner with a direct app.yaml that the Space tree shows, the Space root included as ownerPath \".\", with runtimeType, manifest validity, diagnosticCount and hasReadme. App owners inside child Spaces, markers hidden by Git ignore or Space settings and directories inside an App's ordinary source folders are not listed. Read-only: does not launch setup/start, open a URL, read Variable/Secret values or write files.",
            schema(&[space_id()], &[]),
            read_only_ann(),
            Some(list_apps_output_schema()),
        ),
        def(
            "get_app",
            "Describe one App by its owner directory: runtimeType, the declared url of a process or url App, manifest diagnostics, and the README of the owner (the App's Description tab, any name case) read as Markdown: path relative to the Space, frontmatter as meta, body without interpretation. The README is how the App's author tells agents how to work with it. A body over 16384 bytes is cut with truncated=true; read the full text from readme.path with your file tools or the reader of that source (read_page, read_collection_item, read_collection_readme, read_space_readme). readme is null when the owner has none; an unreadable README gives readme.diagnostic and the rest of the description. NOT_AN_APP means the directory has no app.yaml. Read-only: does not launch setup/start, open a URL, read Variable/Secret values or write files.",
            schema(
                &[
                    space_id(),
                    (
                        "ownerPath",
                        json!({
                            "type": "string",
                            "description": "App owner directory relative to the selected Space, as list_apps returns it; \".\" or \"\" for the Space root."
                        }),
                    ),
                ],
                &["ownerPath"],
            ),
            read_only_ann(),
            Some(get_app_output_schema()),
        ),
        def(
            "get_svode_guide",
            "Return agent-facing guidance for working with Svode Pages, Apps, owner README content, managed file assets, Collections, Collection items, metadata, and schema tools.",
            obj(vec![]),
            read_only_ann(),
            None,
        ),
    ]
}

pub fn is_mutating_tool(name: &str) -> Option<bool> {
    definitions()
        .into_iter()
        .find(|definition| definition.name == name)
        .map(|definition| annotations_are_mutating(definition.annotations.as_ref()))
}

fn annotations_are_mutating(annotations: Option<&ToolAnnotations>) -> bool {
    annotations.is_none_or(|annotations| annotations.read_only_hint != Some(true))
}

/// The Git rules for agents in a Svode project. The guide, the MCP server
/// instructions and the Svode skill state them in the same words.
macro_rules! git_rules {
    () => {
        r#"Git in a Svode project:
- These rules apply in the repositories of the Svode project: its root and its Spaces. In a nested repository that is not a Space, for example a code clone in a folder that the root `.gitignore` excludes, work by the rules of that repository: branches, commits, push and PRs there are ordinary work.
- The Svode app commits and syncs the project. Without an explicit request from the user in the current conversation, do not run `git commit`, `commit --amend`, `push`, `pull`, `merge`, `rebase`, `reset`, `stash`, `clean`, or `checkout` or `switch` of branches.
- When the user asks for Git work: integrate with merge, not rebase; never force-push or rewrite published history; never skip hooks (`--no-verify`); never change Git config; do not delete branches or tags unless asked; add files by explicit paths.
- For a conflict or Git operation that Svode handed over: change only the listed files; keep what each side added unless the user decided otherwise; keep JSON, YAML and frontmatter valid and free of conflict markers; finish a merge with a commit that adds the resolved files by explicit paths and nothing else; continue or abort another operation as the user asked; do not publish: Svode pushes.
- Do not edit `.svode/order.json` or the pointers of child Spaces to resolve a conflict: Svode merges them. Change structure through Svode tools or `svode` commands."#
    };
}

pub const GIT_RULES: &str = git_rules!();

pub fn guide_text() -> &'static str {
    concat!(
        r#"Svode MCP guide:
- Target: Svode MCP is a tools-only local product API. It currently negotiates protocolVersion 2025-06-18 for client compatibility while using 2025-11-25-friendly tool definitions: object inputSchema, optional outputSchema only when it matches structuredContent, annotations, and tools/list pagination tolerance.
- Mutating tools do not autocommit. They return changedPaths in structuredContent. Svode app owns commit/sync/autocommit policy.
- A mutation of a repository with a remote needs current write evidence. REPOSITORY_ACCESS_DENIED carries status, reason and hint and writes nothing: MCP never probes the remote itself, so verify access with `svode git access verify` for that Space or in the Svode app, then retry.
- get_git_status lists at most 20000 changed paths, conflicts first. omittedFiles above 0 means the list is partial: totalFiles and the has* flags still cover every path, so never treat a path missing from files as unchanged.
- A title change whose rename would also write other repositories that refuse keeps the new title and the current filename: the result has a filename_rename_deferred warning with reason repository_access_denied and blockers. Verify access for those repositories, then save the same title again to rename.

"#,
        git_rules!(),
        r#"

Structure choice:
- Use a standalone Page for narrative notes, specs, plans, and one-off knowledge.
- Use a directory-backed Page when one Page naturally owns subpages/assets.
- Use a Collection for repeated structured data: tasks, backlog, CRM contacts, customers, OKRs, assets, inventory, bugs, sprints, meetings, or anything that should be queried, filtered, sorted, or shown as a table/board/calendar/list/gallery.
- Do not create a plain wrapper folder for one Collection. create_collection already creates the directory Collection with README.md owner identity plus schema.yaml.
- If a leaf Page, directory-backed Page, or bare folder already exists and should become structured data, use convert_to_collection in place.
- Existing custom frontmatter values are user data. Adding a same-name column promotes those values into schema semantics.

Space targeting:
- Call list_spaces before cross-space work. The result includes the root project space and child spaces.
- Use spaceId "root" to explicitly target the project root space.
- Use a child space id from list_spaces to target a child space.
- Omit spaceId or pass null only when you intentionally want the active/default space; null is not a stable alias for root when a child space is active.

Projects and Spaces:
- create_space (`svode space create <folder> --name <name> [--git-type inline|independent|submodule]`) adds a child Space to the target project; create_project (`svode project create <path> [--name <name>]`, in MCP an absolute path) starts a new project in a new folder or in an existing one without .svode/config.json, Git repositories included, and registers it in the project list of this device, so Svode Desktop shows it on Home. On a protected server the folder must also have no prior Svode registration, .svode directory or other Svode management records. Both work in the CLI and in Svode MCP, with or without the desktop app, and give the files, Git effects and storage defaults of Svode Desktop. Create a project or a Space only with them: never write `.svode/` yourself.
- Create a Space for a separate area of work with its own audience, access or sync boundary, Routine owner or README context. A part of the same work is a Page or a folder; repeated records are a Collection.
- Git types of a Space:
  - inline (default): a folder in the root repository that reaches the members together with it. In a project without Git it is created without Git effects.
  - independent: its own repository, excluded from the root by a `.gitignore` line, without a remote: members do not get its content until a remote is set in Svode Desktop. For example personal or client data.
  - submodule: a new empty repository registered in the root. The gitlink appears in the root after the first commit of the Space, and the new repository commits manually.
  - A Git project has no Space type outside Git: the closest is independent, outside the root repository.
- Choose inline by default. A separate repository is justified by a different circle of access, not by its topic: Git cannot hide a part of a repository. Choose independent or submodule when the user asked for a separate repository or the content is private, and independent for closed content: the root keeps only its address, without a pointer. When in doubt, ask the user: MCP and the CLI can neither delete a Space nor turn an inline Space into a separate repository, so you cannot undo a wrong choice yourself.
- An existing content repository becomes a Space by clone, which the user does in Svode Desktop (New space → Clone). submodule never attaches an existing repository.
- A code repository with its own process (branches, PRs, someone else's upstream) is never made a Space, neither by clone in Svode Desktop nor as a submodule: Svode would write `.svode/`, a README and a `.gitignore` block into it, automatic commits would bypass its PRs and a submodule pointer would change with every branch. Keep it an ordinary clone in a folder that the root `.gitignore` excludes.
- Project or Space: inside a project create a Space (PROJECT_NESTED points there); outside any project create a project, best in the directory of this session. Put the root at the widest level of the user's work and its directions into its Spaces: Spaces do not nest, and a finished project cannot later become a Space of another one.
- A project in an existing repository adds `.svode/`, a README and a `.gitignore` block to its history. Do it without asking only in the user's own repository. When the repository has an upstream (`git remote -v` shows it; the result reports repositories[].upstream) or is worked on through PRs, ask the user first; the alternative is a separate project with the code cloned into an excluded folder. Today a repository with a remote is refused with REPOSITORY_ACCESS_DENIED until write access is verified on this device: the user opens the folder in Svode Desktop (Open folder), or you ask the user.
- Creation never commits. The result names per repository who commits it: commit.by "desktop" means Svode Desktop commits the creation by the user's structural commit setting, with the message it names, now or when it opens the project; commit.by "manual" (reason structural_commits_off or new_repository) means the changes wait for a manual commit, which you make only on the user's request under the Git rules above. A project without Git (gitNotFound true) has nothing to commit.
- Remote, storage strategy, LFS and commit settings are changed in Svode Desktop → Settings → Git / Storage (the settings field of the result); MCP and the CLI have no such operations. The result reports the storage the creation applied and whether a repository has an upstream.
- Session after create_project: an MCP session served without the desktop app (headless) and started outside any project addresses the created project from its next call (session.addressesCreatedProject true); a session that already had a project keeps it. Through the running desktop app each call addresses the project of the calling agent's directory, and a call from outside any project addresses the active window, so the next calls reach the new project only when it contains that directory. Otherwise follow session.hint: `svode --project <path>` or a new agent session in its folder. The CLI addresses every command by its directory or --project.
- registration.registered false (reason no_device_directory) means the device has no Svode config directory: the user opens the folder in Svode Desktop to list the project.
- Codes, each refusal writing nothing: INVALID_PATH (a Space folder that is not one segment of ASCII letters, digits, '-' and '_', or a relative project path in MCP: fix the input), FILE_ALREADY_EXISTS (the Space folder exists: choose another folder), PROJECT_ALREADY_EXISTS (the folder already holds a project: work in it), PROJECT_NESTED (the folder is inside the project named in project: create a Space there), PATH_NOT_ACCESSIBLE (not a writable folder), GIT_NOT_FOUND (independent and submodule need Git: install Git or use inline), REPOSITORY_ACCESS_DENIED (write access is not verified: for a Space verify it with `svode git access verify` or in the desktop app and retry; for a project see above), SOURCE_BUSY (another Svode process writes the root config or the project list: retry later), INVALID_PROJECT_CONFIG (the root config is unreadable, for example during a merge: resolve it first). A failure after the first write removes what the call created; remaining lists what it could not remove.

Index-backed reads:
- search_pages, query_collection_items and the Knowledge tools answer from the Svode index and return `index`: status fresh, or partial when some sources could not be read and their earlier rows are kept, plus verifiedAt and diagnostics.
- INDEX_UNAVAILABLE means the index of a Space could not be prepared, for example because its index file cannot be opened or rebuilt; the diagnostics name the Space and the reason. It is not an empty result: do not conclude that nothing matches.

Routine workflow:
- Call list_spaces, then list_collections when needed, before working with Routines. Every Routine tool requires a non-null explicit spaceId: use "root" for the project owner or a child id from list_spaces; add collectionPath only for an existing Collection owner.
- Use list_routines for bounded body-less discovery and get_routine for the normalized definition, Markdown body, and fingerprint. Definitions with missing, malformed, or duplicate portable id remain visible with routineId null and an exact recovery path, but fail closed for addressed tools. Device-local automatic authority and last/next run fields are evidence, not a promise that a Routine can run now.
- A run_agent action names its executor by reference: call list_agent_actors with the same spaceId (for a Collection owner, the Space of that Collection) and pass one of its agents[].reference values as action.executor. Its agents are the Space's own Agent Actors and, for a child Space, those of root; diagnostics catalog_unavailable and ambiguous_actor_id mean an empty or short agents list is not proof that the Space has no agents. Each agent has one binding: kind agent names the agent and the values of its settings as the agent names them (a setting left out runs with the agent's native default), kind participant runs on each device with the default agent its participant chose; the approval mode and the default agent stay on the device and are not in the list. list_actors returns people for actor fields, never executors.
- Use create_routine, update_routine, and delete_routine for managed source changes. Update/delete require the last-read fingerprint; a conflict returns the current fingerprint without writing. Create/update validate the complete candidate and return canonical changedPaths. These tools never autocommit.
- run_routine is served only through the running Svode desktop app; `svode-mcp --project` and the `svode` CLI do not launch Routines. Use run_routine only for an explicit one-time launch of a manual or schedule Routine, with the last-read fingerprint. It returns started or already_running launch/session identity immediately; blocked and failed outcomes keep stable recovery evidence. It never runs event Routines, waits for completion, changes automatic authority/checkpoints, or autocommits. A Routine-launched agent cannot use run_routine or save enabled automation, preventing hidden recursive agent execution.
- Saving an enabled schedule/event requires confirmAutomaticExecution=true, but that acknowledgement never enables owner-local device authority. Never address or edit raw .routines paths through MCP; Routine definitions belong to the Routine domain tools and owner resolver.

Metadata and fields:
- System metadata is title, icon, description, cover, created, and updated. Do not create custom columns for these. For a Collection item, update_collection_item_fields accepts title, icon, description, and cover in the same atomic map as custom fields; created and updated remain read-only.
- Use create_page with parentPath + title for both standalone Pages and Collection items. Put initial Collection values in properties; never pass system metadata keys inside properties. Always continue with the returned canonical path.
- In create_page, omitting template applies the parent Collection's default. Use a slug from list_collection_templates as template: {"slug":"..."}, or use template: {"mode":"none"} to bypass templates. Omitted content inherits the selected template's body and an empty string clears it.
- Collection identity lives in README.md owner metadata. Schema.yaml stores columns, views, system field labels, and template settings. Use the Collection README tools for that owner content.
- Use domain tools, not direct filesystem writes, for everything that changes frontmatter, names, structure, schema or system folders: update_page_metadata for standalone Page metadata, owner-specific metadata tools for Space/Collection README content, schema tools for columns/views, and update_collection_item_fields for atomic Collection item metadata/property changes. The body below the frontmatter is the exception described under Body saves.

Body saves:
- With file access, edit the text below the frontmatter of an existing Page, Collection item or owner README with your own tools: keep the frontmatter byte for byte, the line endings and the file location. Svode picks the edit up. write_page, update_collection_item_body, write_space_readme and write_collection_readme are the path for clients without file access.
- Every body write requires sourceVersion: the token returned by the read of that source (read_page, read_collection_item, read_space_readme, read_collection_readme) or by the previous write, create, metadata or fields result of the same source. Pass it whole.
- SOURCE_STALE means the source changed after you read it: read it again and reapply your change to the current text; never resend the old body with the new version. SOURCE_BUSY means another Svode operation is writing the same repository: retry later. Neither writes anything. If a response is lost, read the source and compare its sourceVersion before retrying.
- write_page, write_space_readme and write_collection_readme treat missing/null title as body-only; a title string saves body and title together using managed naming. update_collection_item_body is always body-only.
- A successful body save returns the actual canonical path, newPath on rename, actual changedPaths (empty for no-op), warnings and the sourceVersion of the result. Collection writes also return the canonical collectionPath. Use these returned paths and versions for subsequent calls.
- A rejected combined body/title save restores the complete affected source set. PAGE_WRITE_RECOVERY_FAILED reports failed restoration and affected paths; inspect them before retrying. Filename warnings and projection_update_failed are applied outcomes: do not repeat the write as though it failed. Git commit remains separate.

Structural work and integrity:
- Files-first work covers the body text described under Body saves and new plain Markdown Pages in an existing folder without a schema; create them directly and Svode picks them up. Everything that changes frontmatter, names, structure, schema, attachments or system folders goes through Svode tools.
- Do not construct `.svode/order`, relation migrations, managed `.assets/` paths, renames, moves, or Collections manually. Rename a Page, Collection item, or Collection with a README by changing its title as described under Renaming; use rename_content only for a folder without a title, including a Collection without a README (it refuses every other target) and move_content, reorder_content, reorder_spaces, convert_page_to_leaf, or convert_to_collection for the other structural changes so Svode preserves relations, backlinks, sidebar order, and indexes. Discover spaces with list_spaces; root is `spaceId: "root"`, while reorder_spaces accepts child ids only.
- Every write addressed through a Space stays inside it: a registered child Space owns its directory and everything in it, so a write from the Space that registers it with a source, parent, destination or Collection there (delete, move, create, conversion, duplicate, title, metadata, body, import, Collection columns and views) fails with PATH_IN_OTHER_SPACE and changes nothing. Run it in that child Space with its spaceId and a path relative to it; removing a Space from the project is not a Page or Collection delete.
- move_content moves under a folder, Collection, folder Page (or its README.md) or leaf Page, or to the space root with an empty toParent. A leaf Page parent becomes `<name>/README.md` first, and a folder Page the move leaves holding nothing but its README.md becomes a leaf again, in the same operation; convertedParents reports both, so continue with the returned paths. A missing parent is FILE_NOT_FOUND and creates no folder; a file that is not a Markdown Page, the moved content itself or a path inside it is UNSUPPORTED_MOVE_PARENT.
- Structural tools do not autocommit and return changed/touched paths. rename_content and move_content apply all their effects or none: when any step fails they restore every touched file, return the error and leave no pending change. PAGE_WRITE_RECOVERY_FAILED names the paths that could not be restored; inspect them before retrying. convert_to_collection is in-place and manages Page/Collection identity; convert_page_to_leaf applies only to a supported directory-backed Page and does not demote a Collection or remove schema.yaml.
- When structural files changed outside Svode (by hand, Git or another program), run validate_collection_integrity for the Collection or selected Space and repair every reported relation target, missing Collection item, or stale order reference before continuing.

Renaming:
- Renaming a Page (leaf, directory-backed, or Collection item) or a Collection with a README means changing its title: update_page_metadata, update_collection_item_metadata, update_collection_item_fields, or update_collection_metadata, or write_page/write_collection_readme with a title. Svode renames the file or directory to match, rewrites links to it (including link text that followed the old name), relations (for a Collection also the relation schemas that target it), and sidebar order in one rollback, and returns the actual path and changedPaths. Continue with the returned path.
- When the new name is taken, the title is saved and the filename kept with warning filename_rename_collision. When a relation schema or another repository blocks the rename, the title is saved with warning filename_rename_deferred: fix the cause, then save the same title again to rename. Both are applied outcomes, not failures.
- The title of a Space README (update_space_metadata, write_space_readme) never renames the Space or its directory.
- rename_content renames only a folder without a title in its parent. A Collection without a README has no title: rename it with rename_content, which rewrites the relation schemas that target it like move_content; update_collection_metadata refuses it with FILE_NOT_FOUND. rename_content refuses a Page, Collection item, or Collection with a README with TITLE_RENAME_REQUIRED (change its title instead) and a file, child Space directory, or system or hidden path with UNSUPPORTED_RENAME_TARGET; a refusal changes nothing. A sibling with the same name ignoring case and Unicode normalization fails with FILE_ALREADY_EXISTS; a case-only rename of the folder itself is allowed.

Managed colocated attachments:
- To use a new local image, media file, or attachment, call import_asset with the existing Page, Collection item, or owner README contentPath and an absolute local sourcePath. The source is copied, never moved. A leaf Page may become `<name>/README.md`; always use the returned canonical contentPath for the next content or metadata tool call.
- The managed copy is a direct child of its content owner. Svode applies portable filename projection, allocates collisions without overwriting a sibling, publishes only a complete file, and preserves Page relations, backlinks, order, and index handoff during a leaf conversion. It does not change body/cover automatically and does not autocommit.
- Use markdownUrl exactly as returned in write_page, update_collection_item_body, or an owner README write tool. For a cover, pass coverPath exactly as returned as cover.path. attachmentPath and coverPath are relative to the selected Space; markdownUrl is relative to the returned contentPath. changedPaths reports project-relative files changed by the complete managed operation.
- `.assets/` is a read-compatibility pool for existing links, not a placement for new managed imports. Do not construct new `.assets/` paths or register attachment metadata in SQLite, and do not create or change AGENTS.md for asset handling.

Property semantics:
- Always read get_collection_schema before schema changes.
- actor is for assignee/owner/reviewer/participants. Values are canonical email strings, or arrays of canonical emails when the column allows multiple actors. Use list_actors first; do not create select options from people names.
- status is workflow state with groups todo, in_progress, and done. A collection should have at most one status column.
- boolean is a two-state field. Values are JSON true/false, or null to clear the stored key; do not use string surrogates such as checked/unchecked or on/off. Use display checkbox for completion, confirmation, verification, or consent semantics. Use display switch for a maintained enabled, active, published, available, or permission state with immediate effect. If the intent is ambiguous, omit display so the safe default remains checkbox. On unrelated column updates, preserve the existing display instead of reinterpreting it.
- unique_id is read-only after creation/materialization. Do not write unique_id through update_collection_item_fields.
- date is for due dates, events, and calendar views. Calendar views require date_field.
- email and phone should use typed email/phone fields and sensitivity pii for contact data.
- relation columns use relation for the target collection path and optional relation_scope for a target outside the current scope. Omit relation_scope or set it null for the same scope; use "root" to target the project root; use {"type":"space","id":"<spaceId>"} to target a registered ready child space. Use list_spaces to discover space ids, and list_collections with that spaceId to discover target collection paths. two_way is supported for same-scope and root/child-space relations; the reverse column stores the reciprocal relation_scope.
- relation values are Collection item path refs inside the target Collection, not row IDs. For cross-scope relations the value is still relative to the target Collection; the target scope lives in the schema column.
- gallery views use card_cover. Board group_by should be status, select, or a single actor field.
- For select/status fields, define options with useful colors/icons when possible.

Apps authoring:
- An App is any registered Space/Page/Collection directory with one direct app.yaml. Choose exactly one runtime: static for repository-owned frontend files, process for a command started by Svode, or url for an already-running service. The host is generic; API admin tools, database UIs, installed frontend projects, existing local services, and URL-only tools use these same three recipes.
- Static shape: `runtime: { type: static, publicRoot: public, entry: index.html }`. Process shape: `runtime: { type: process, start: { argv: [bun, run, dev] }, url: http://127.0.0.1:3210 }`; optional setup accepts argv, cwd, and relative inputs. URL shape: `runtime: { type: url, url: https://example.com }`. Use expanded YAML when readability matters.
- Process `environment` is a top-level string-to-string mapping. Literal text and one or more `${NAME}` substitutions are supported; `$${NAME}` emits literal `${NAME}`. Names match `[A-Za-z_][A-Za-z0-9_]*`. No recursive expansion, defaults, functions, or expressions exist. Static and url Apps cannot declare environment.
- Never write credentials into app.yaml. Convert credentials supplied in a prompt into `${NAME}` references and tell the user to provide values in Settings → Variables. Variable values stay on this device; Secret values stay in the OS Keychain, so a clone may require local setup.
- Before writing app.yaml, call validate_app_manifest with the complete candidate; repair all diagnostics, write the exact validated YAML into the target owner directory, then read it back and validate again after edits. The validator is read-only and never launches setup/start or reads secret values. After a valid process App is opened, missing names block launch until the user creates each name or binds it to an existing entry. Changed values apply on the next setup/start or explicit restart.
- Theme: the page of a static, process or url App sees the effective Svode theme in `prefers-color-scheme` and follows a theme change without a reload, as a `change` event of `matchMedia("(prefers-color-scheme: dark)")`. Support light and dark through this media query: Svode adds no `data-theme`, `color-scheme` or URL parameter to an App page.

Apps for agents:
- Find Apps with list_apps (`svode app list`): the App owners of a Space as its tree shows them, the root as ownerPath ".", with runtimeType, valid, diagnosticCount and hasReadme. Describe one with get_app (`svode app show <owner>`): runtimeType, the declared url of a process or url App, manifest diagnostics and readme, the README of its Description tab with path relative to the Space, meta and body. Both are read-only and work in the CLI and in Svode MCP with or without the desktop app.
- An App's README is where its author tells agents how to work with it; there is no other place for agent instructions, and app.yaml has no field for them. When a task touches an App's data or code, read get_app first and follow its README. Svode does not interpret the README, install anything it names or add it to your session. A body over 16384 bytes comes with readme.truncated=true: read the full text from readme.path with your file tools or the reader of that source (read_page, read_collection_item, read_collection_readme, read_space_readme). readme null means the App has no README; readme.diagnostic means it could not be read.
- When you create an App, describe in its README how an agent works with it, best in a section for agents: what the App shows, which files hold its data, which commands update it.
- A tool with its own agent integration (skill, MCP server, plugin or CLI) is set up its own way: the App is a window over its output, and its README says how to install that integration when an agent needs it. Svode does not install, register or proxy another tool's integration and never writes App servers or skills into agent configs.
- get_app_status and control_app are served only through the running Svode desktop app for a project open in its window or the exact retained running App of a closed window; a different App cannot be started this way in a closed project; `svode-mcp --project` and the `svode` CLI have neither. get_app_status is read-only: it never launches the App and never reads Variable values or Secrets; it returns the state, the declared url and whether it answers, diagnostics, the bounded stdout/stderr tail of the last setup/start and the Variable names app.yaml references. control_app acts on the same process as the App surface: start returns a starting or ready process as is and otherwise launches it like opening the App; restart starts anew reusing setup; rerun_setup starts anew repeating setup; stop stops only the process Svode manages and leaves an external service running. The open App surface shows what you changed.
- Codes: NOT_AN_APP (the directory has no app.yaml), APP_MANIFEST_INVALID (fix app.yaml, validate it, retry), APP_RUNTIME_WITHOUT_PROCESS (a static or url App has no process to control), APP_PROJECT_NOT_OPEN (ask the user to open the project in Svode), APP_VARIABLES_BLOCKED (names the missing or unreadable Variables without values: the user sets them in Settings → Variables; you cannot), APP_LAUNCH_FAILED (carries the status with its logs).
- Author loop of a process App: validate_app_manifest, write app.yaml, control_app start, get_app_status for the state and logs, fix the recipe or the code, control_app restart, repeat until ready. restart reruns setup by itself when its declaration, environment or declared inputs changed; use rerun_setup when setup must run again for another reason.
- An open static App window reloads by itself once its files under publicRoot change; a process or url App updates its own frontend."#
    )
}

fn validate_app_manifest_output_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "valid": { "type": "boolean" },
            "runtimeType": { "type": ["string", "null"], "enum": ["static", "process", "url", null] },
            "settingsReferences": { "type": "array", "items": { "type": "string" } },
            "diagnostics": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "code": { "type": "string" },
                        "path": { "type": "string" },
                        "message": { "type": "string" }
                    },
                    "required": ["code", "path", "message"]
                }
            }
        },
        "required": ["valid", "runtimeType", "settingsReferences", "diagnostics"]
    })
}

fn app_runtime_type_schema() -> Value {
    json!({ "type": ["string", "null"], "enum": ["static", "process", "url", null], "description": "Null for an invalid manifest." })
}

fn list_apps_output_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "apps": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "ownerPath": { "type": "string", "description": "Owner directory relative to the Space; \".\" for the Space root." },
                        "runtimeType": app_runtime_type_schema(),
                        "valid": { "type": "boolean" },
                        "diagnosticCount": { "type": "integer", "minimum": 0 },
                        "hasReadme": { "type": "boolean" }
                    },
                    "required": ["ownerPath", "runtimeType", "valid", "diagnosticCount", "hasReadme"]
                }
            }
        },
        "required": ["apps"]
    })
}

fn get_app_output_schema() -> Value {
    let manifest_diagnostics =
        validate_app_manifest_output_schema()["properties"]["diagnostics"].clone();
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "ownerPath": { "type": "string" },
            "runtimeType": app_runtime_type_schema(),
            "valid": { "type": "boolean" },
            "url": { "type": ["string", "null"], "description": "Declared URL of a process or url App." },
            "diagnostics": manifest_diagnostics,
            "readme": {
                "anyOf": [
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "path": { "type": "string", "description": "README path relative to the Space." },
                            "meta": { "type": ["object", "null"], "description": "Frontmatter of a readable README." },
                            "body": { "type": ["string", "null"], "description": "Body of a readable README, at most 16384 bytes." },
                            "truncated": { "type": "boolean" },
                            "warnings": { "type": "array", "items": { "type": "object" } },
                            "diagnostic": {
                                "anyOf": [
                                    {
                                        "type": "object",
                                        "additionalProperties": false,
                                        "properties": {
                                            "code": { "type": "string", "enum": ["invalid_encoding", "unreadable"] },
                                            "message": { "type": "string" }
                                        },
                                        "required": ["code", "message"]
                                    },
                                    { "type": "null" }
                                ]
                            }
                        },
                        "required": ["path", "meta", "body", "truncated", "warnings", "diagnostic"]
                    },
                    { "type": "null" }
                ]
            }
        },
        "required": ["ownerPath", "runtimeType", "valid", "url", "diagnostics", "readme"]
    })
}

fn def(
    name: &'static str,
    description: &'static str,
    input_schema: Value,
    annotations: ToolAnnotations,
    output_schema: Option<Value>,
) -> ToolDefinition {
    ToolDefinition {
        name,
        description,
        input_schema,
        output_schema,
        annotations: Some(annotations),
        changes: &[],
    }
}

impl ToolDefinition {
    fn changing(mut self, changes: &'static [ChangedObject]) -> Self {
        self.changes = changes;
        self
    }
}

fn read_only_ann() -> ToolAnnotations {
    ToolAnnotations {
        read_only_hint: Some(true),
        destructive_hint: Some(false),
        idempotent_hint: Some(true),
        open_world_hint: Some(false),
    }
}

fn write_ann(destructive: bool, idempotent: Option<bool>) -> ToolAnnotations {
    ToolAnnotations {
        read_only_hint: Some(false),
        destructive_hint: Some(destructive),
        idempotent_hint: idempotent,
        open_world_hint: Some(false),
    }
}

fn routine_run_ann() -> ToolAnnotations {
    ToolAnnotations {
        read_only_hint: Some(false),
        destructive_hint: Some(true),
        idempotent_hint: Some(false),
        open_world_hint: Some(true),
    }
}

/// Control of an App process runs a project command: high-risk for client
/// confirmation, like an explicit Routine launch.
fn app_control_ann() -> ToolAnnotations {
    routine_run_ann()
}

fn app_owner_path_req() -> (&'static str, Value) {
    (
        "ownerPath",
        json!({
            "type": "string",
            "description": "App owner directory relative to the selected Space: the directory with app.yaml; \".\" or \"\" is the Space root."
        }),
    )
}

fn schema(props: &[(&'static str, Value)], required: &[&str]) -> Value {
    let mut properties = serde_json::Map::new();
    for (name, value) in props {
        properties.insert((*name).to_string(), value.clone());
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
        "required": required,
    })
}

fn obj(props: Vec<(&'static str, Value)>) -> Value {
    schema(&props, &[])
}

fn nullable(schema: Value) -> Value {
    json!({ "anyOf": [schema, { "type": "null" }] })
}

fn space_id() -> (&'static str, Value) {
    (
        "spaceId",
        json!({"type": ["string", "null"], "description": "Svode MCP space id. Use \"root\" for the project root, a child id from list_spaces for a child space, or null/omit for the active/default space."}),
    )
}

fn routine_space_id() -> (&'static str, Value) {
    (
        "spaceId",
        json!({
            "type": "string",
            "minLength": 1,
            "description": "Required explicit Routine owner Space id. Use \"root\" for the project owner or a registered ready child id from list_spaces. Null and omission are rejected."
        }),
    )
}

fn agent_actors_space_id() -> (&'static str, Value) {
    (
        "spaceId",
        json!({
            "type": "string",
            "minLength": 1,
            "description": "Required explicit Space id: \"root\" for the project or a registered ready child id from list_spaces. For a Collection owner of a Routine, pass the Space of that Collection. Null and omission are rejected."
        }),
    )
}

fn routine_collection_path_opt() -> (&'static str, Value) {
    (
        "collectionPath",
        json!({
            "type": ["string", "null"],
            "minLength": 1,
            "description": "Optional repo-relative directory of an existing Collection in the selected Space. Omit/null for the project or Space owner. No absolute paths, '..', .git/**, .svode/**, or raw .routines/** addresses."
        }),
    )
}

fn routine_definition_req() -> (&'static str, Value) {
    (
        "definition",
        json!({
            "type": "object",
            "additionalProperties": false,
            "description": "Complete portable Routine definition. Server-side owner-aware validation remains authoritative.",
            "properties": {
                "name": { "type": "string", "minLength": 1, "maxLength": 240 },
                "description": { "type": ["string", "null"], "maxLength": 2000 },
                "enabled": {
                    "type": ["boolean", "null"],
                    "description": "Only schedule/event triggers may set enabled. enabled=true requires confirmAutomaticExecution=true."
                },
                "trigger": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": { "type": { "const": "manual" } },
                            "required": ["type"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "const": "schedule" },
                                "cron": { "type": "string" },
                                "timeBasis": {
                                    "oneOf": [
                                        {
                                            "type": "object",
                                            "additionalProperties": false,
                                            "properties": { "mode": { "const": "local" } },
                                            "required": ["mode"]
                                        },
                                        {
                                            "type": "object",
                                            "additionalProperties": false,
                                            "properties": {
                                                "mode": { "const": "fixed" },
                                                "timezone": { "type": "string" }
                                            },
                                            "required": ["mode", "timezone"]
                                        }
                                    ]
                                },
                                "missedRuns": { "type": "string", "enum": ["skip", "run_once"] }
                            },
                            "required": ["type", "cron", "timeBasis", "missedRuns"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "const": "event" },
                                "event": {
                                    "type": "string",
                                    "enum": [
                                        "collection.entry_created",
                                        "collection.field_changed",
                                        "collection.entry_deleted"
                                    ]
                                },
                                "match": {
                                    "anyOf": [
                                        {
                                            "type": "object",
                                            "additionalProperties": false,
                                            "properties": {
                                                "field": { "type": "string", "minLength": 1 },
                                                "from": {},
                                                "to": {}
                                            },
                                            "required": ["field"]
                                        },
                                        { "type": "null" }
                                    ]
                                }
                            },
                            "required": ["type", "event"]
                        }
                    ]
                },
                "action": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "const": "run_agent" },
                                "executor": {
                                    "type": "string",
                                    "pattern": "^agent:[0-9a-hjkmnp-tv-z]{26}$",
                                    "description": "Agent Actor reference agent:<lowercase-ulid>. Take it from list_agent_actors with the same spaceId; a Collection owner uses the Space of its Collection."
                                }
                            },
                            "required": ["type", "executor"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "type": { "const": "update_properties" },
                                "target": { "const": "trigger.entry" },
                                "set": {
                                    "type": "object",
                                    "minProperties": 1,
                                    "additionalProperties": true
                                }
                            },
                            "required": ["type", "target", "set"]
                        }
                    ]
                },
                "body": { "type": "string" }
            },
            "required": ["name", "trigger", "action", "body"]
        }),
    )
}

fn source_version_req() -> (&'static str, Value) {
    (
        "sourceVersion",
        json!({
            "type": "string",
            "minLength": 1,
            "description": "Opaque sourceVersion returned by the read of this source or by its previous write, create, metadata or fields result. Pass it whole. A mismatch fails with SOURCE_STALE without writing."
        }),
    )
}

fn expected_routine_fingerprint_req() -> (&'static str, Value) {
    (
        "expectedFingerprint",
        json!({
            "type": "string",
            "minLength": 1,
            "description": "Exact fingerprint returned by get_routine/list_routines. A mismatch returns the current fingerprint without writing."
        }),
    )
}

fn confirm_automatic_execution_opt() -> (&'static str, Value) {
    (
        "confirmAutomaticExecution",
        json!({
            "type": ["boolean", "null"],
            "description": "Required as true whenever the resulting schedule/event definition has enabled=true. This acknowledges saved automatic behavior but never changes owner-local device authority."
        }),
    )
}

fn knowledge_scope() -> (&'static str, Value) {
    (
        "scope",
        json!({
            "type": ["string", "null"],
            "enum": ["space", "project", null],
            "description": "Knowledge scope. Omit/null for the bounded frozen caller Space; use project only for explicit cross-Space discovery."
        }),
    )
}

fn knowledge_kinds_opt(name: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": ["array", "null"],
            "items": {
                "type": "string",
                "enum": ["page", "collection", "agent_instruction", "skill"]
            },
            "uniqueItems": true,
        }),
    )
}

fn knowledge_edge_kinds_opt() -> (&'static str, Value) {
    (
        "edgeKinds",
        json!({
            "type": ["array", "null"],
            "items": {
                "type": "string",
                "enum": ["links_to", "relation", "member_of", "references"]
            },
            "uniqueItems": true,
        }),
    )
}

fn bounded_int_opt(name: &'static str, minimum: usize, maximum: usize) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": ["integer", "null"],
            "minimum": minimum,
            "maximum": maximum,
        }),
    )
}

fn str_req(name: &'static str) -> (&'static str, Value) {
    (name, json!({"type": "string"}))
}

fn str_opt(name: &'static str) -> (&'static str, Value) {
    (name, json!({"type": ["string", "null"]}))
}

fn str_array_req(name: &'static str, description: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({"type": "array", "description": description, "items": {"type": "string"}}),
    )
}

fn path_req(name: &'static str, description: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": "string",
            "description": format!("{description} Must be repo-relative: no absolute paths, '..', .git/**, or .svode/**.")
        }),
    )
}

fn path_opt(name: &'static str, description: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": ["string", "null"],
            "description": format!("{description} Must be repo-relative when provided: no absolute paths, '..', .git/**, or .svode/**.")
        }),
    )
}

fn markdown_path_req(name: &'static str, description: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": "string",
            "description": format!("{description} Must end with .md and be repo-relative: no absolute paths, '..', .git/**, or .svode/**.")
        }),
    )
}

fn source_file_path_req() -> (&'static str, Value) {
    (
        "sourcePath",
        json!({
            "type": "string",
            "description": "Absolute path to a readable local regular file. The file is copied, never moved; directories, symbolic links, URLs, and base64 data are not accepted."
        }),
    )
}

fn collection_path_req(name: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": "string",
            "description": "Repo-relative collection directory path that contains schema.yaml. Empty string targets a root collection. No absolute paths, '..', .git/**, or .svode/**."
        }),
    )
}

fn collection_path_opt(name: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": ["string", "null"],
            "description": "Optional repo-relative collection directory path containing schema.yaml. Empty string targets a root collection; omit or pass null to validate every collection in the selected space. No absolute paths, '..', .git/**, or .svode/**."
        }),
    )
}

fn int_opt(name: &'static str) -> (&'static str, Value) {
    (name, json!({"type": ["integer", "null"], "minimum": 0}))
}

fn bool_opt(name: &'static str) -> (&'static str, Value) {
    (name, json!({"type": ["boolean", "null"]}))
}

fn bool_opt_desc(name: &'static str, description: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({"type": ["boolean", "null"], "description": description}),
    )
}

fn fields_req(name: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": "object",
            "description": "Atomic Collection item changes keyed by field name. title, icon, description, and cover are supported system fields; created, updated, and unique_id are read-only. actor values are canonical emails; relation values are Collection item path refs.",
            "additionalProperties": true
        }),
    )
}

fn fields_opt(name: &'static str) -> (&'static str, Value) {
    let mut schema = fields_req(name).1;
    schema["description"] = json!(
        "Optional custom schema field values keyed by column name. actor values are canonical emails; relation values are Collection item path refs; do not include unique_id or system metadata."
    );
    (name, nullable(schema))
}

fn cover_opt(name: &'static str) -> (&'static str, Value) {
    (
        name,
        nullable(json!({
            "description": "System metadata cover, not a custom column. For a new local file, first call import_asset and use its returned coverPath; this field is not an upload API.",
            "anyOf": [
                {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "type": { "type": "string", "enum": ["color"] },
                        "value": {
                            "type": "string",
                            "enum": ["neutral", "gray", "red", "orange", "yellow", "green", "blue", "purple", "pink", "brown"],
                            "description": "Color name for color covers."
                        }
                    },
                    "required": ["type", "value"]
                },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "type": { "type": "string", "enum": ["image"] },
                        "path": { "type": "string", "description": "Existing repository image path, preferably the coverPath returned by import_asset. Do not invent a new attachment path here." },
                        "position": { "type": ["integer", "null"], "minimum": 0, "maximum": 100 }
                    },
                    "required": ["type", "path"]
                }
            ]
        })),
    )
}

fn columns_opt(name: &'static str) -> (&'static str, Value) {
    (
        name,
        nullable(json!({
            "type": "array",
            "items": column_schema(),
            "description": "Optional initial schema columns. Do not include title/icon/description/cover/created/updated as custom columns."
        })),
    )
}

fn column_req(name: &'static str) -> (&'static str, Value) {
    (name, column_schema())
}

fn column_patch_req(name: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": "object",
            "description": "Partial column patch. Use get_collection_schema first; only include settings you intend to change.",
            "additionalProperties": false,
            "properties": column_properties(false)
        }),
    )
}

fn column_schema() -> Value {
    json!({
        "type": "object",
        "description": "Svode column definition. Boolean columns use display checkbox for completion/confirmation and switch for maintained enabled/active state; omit display when ambiguous. actor values are canonical emails; relation values are Collection item paths; status options should use todo/in_progress/done groups.",
        "additionalProperties": false,
        "properties": column_properties(true),
        "required": ["name", "type"]
    })
}

fn column_properties(include_name_type: bool) -> Value {
    let mut properties = serde_json::Map::new();
    if include_name_type {
        properties.insert("name".to_string(), json!({"type": "string"}));
        properties.insert(
            "type".to_string(),
            json!({
                "type": "string",
                "enum": ["text", "number", "unique_id", "select", "multi_select", "status", "date", "relation", "actor", "boolean", "url", "email", "phone"]
            }),
        );
    }
    properties.insert("sensitivity".to_string(), json!({"type": ["string", "null"], "enum": ["pii", "none", null], "description": "Use pii for contact data such as email/phone when appropriate."}));
    properties.insert(
        "default".to_string(),
        json!({"description": "Default field value. Must match the column type."}),
    );
    properties.insert("options".to_string(), json!({"type": ["array", "null"], "items": option_schema(), "description": "select/multi_select/status options. status options may include group todo/in_progress/done."}));
    properties.insert(
        "display".to_string(),
        json!({
            "type": ["string", "null"],
            "enum": ["number", "percent", "bar", "ring", "short", "medium", "long", "all_time", "checkbox", "switch", null],
            "description": "Type-specific presentation. For boolean use checkbox for completion/confirmation, switch for maintained enabled/active state, or omit/null for the default checkbox. Preserve the current value on unrelated updates. This never changes boolean JSON true/false/null value semantics."
        }),
    );
    properties.insert("min".to_string(), json!({"type": ["number", "null"]}));
    properties.insert("max".to_string(), json!({"type": ["number", "null"]}));
    properties.insert("color".to_string(), json!({"type": ["string", "null"]}));
    properties.insert("time_by_default".to_string(), json!({"type": ["boolean", "null"], "description": "date columns: include time by default."}));
    properties.insert(
        "range_by_default".to_string(),
        json!({"type": ["boolean", "null"], "description": "date columns: use ranges by default."}),
    );
    properties.insert("relation".to_string(), json!({"type": ["string", "null"], "description": "relation target Collection path in the target scope. Relation field values are linked Collection item paths inside this Collection, not row IDs."}));
    properties.insert("relation_scope".to_string(), relation_scope_schema());
    properties.insert(
        "limit".to_string(),
        json!({"type": ["string", "null"], "enum": ["one", null]}),
    );
    properties.insert("two_way".to_string(), json!({"type": ["string", "null"], "description": "Optional reverse relation column name."}));
    properties.insert(
        "prefix".to_string(),
        json!({"type": ["string", "null"], "description": "unique_id prefix."}),
    );
    properties.insert("next".to_string(), json!({"type": ["integer", "null"], "minimum": 1, "description": "unique_id next counter. unique_id values are read-only on entries."}));
    properties.insert("multiple".to_string(), json!({"type": ["boolean", "null"], "description": "actor columns: true allows multiple canonical email values."}));
    Value::Object(properties)
}

fn relation_scope_schema() -> Value {
    json!({
        "description": "Optional relation target scope. Omit or null for the current scope; use \"root\" for the project root; use {\"type\":\"space\",\"id\":\"<spaceId>\"} for a registered ready child space. two_way is supported for same-scope and root/child-space relations; reverse columns use the reciprocal relation_scope.",
        "anyOf": [
            { "type": "null" },
            { "type": "string", "enum": ["root"] },
            {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "type": { "type": "string", "enum": ["space"] },
                    "id": { "type": "string", "description": "Svode child space id from list_spaces." }
                },
                "required": ["type", "id"]
            }
        ]
    })
}

fn option_schema() -> Value {
    json!({
        "anyOf": [
            { "type": "string" },
            {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "name": { "type": "string" },
                    "color": { "type": ["string", "null"] },
                    "icon": { "type": ["string", "null"] },
                    "group": { "type": ["string", "null"], "enum": ["todo", "in_progress", "done", null] }
                },
                "required": ["name"]
            }
        ]
    })
}

fn filters_opt(name: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": "array",
            "items": filter_schema(),
            "description": "Optional filters. Omit when not filtering."
        }),
    )
}

fn filter_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "field": { "type": "string", "description": "Column name or supported system field." },
            "op": { "type": "string", "enum": ["eq", "neq", "contains", "not_contains", "contains_any", "not_contains_any", "in", "not_in", "gt", "lt", "gte", "lte", "before", "after", "is_empty", "is_not_empty", "group_eq", "group_neq", "group_in", "group_not_in"] },
            "value": { "description": "Single comparison value." },
            "values": { "type": ["array", "null"], "description": "Multiple comparison values for in/contains_any/group_in style operators." }
        },
        "required": ["field", "op"]
    })
}

fn sort_opt(name: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": "array",
            "items": sort_schema(),
            "description": "Optional sort clauses. Omit when not sorting."
        }),
    )
}

fn sort_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "field": { "type": "string" },
            "desc": { "type": "boolean", "default": false }
        },
        "required": ["field"]
    })
}

fn views_opt(name: &'static str) -> (&'static str, Value) {
    (
        name,
        nullable(json!({
            "type": "array",
            "items": view_schema(),
            "description": "Optional initial collection views."
        })),
    )
}

fn view_req(name: &'static str) -> (&'static str, Value) {
    (name, view_schema())
}

fn view_patch_req(name: &'static str) -> (&'static str, Value) {
    (
        name,
        json!({
            "type": "object",
            "description": "Partial view patch. Only include settings you intend to change.",
            "additionalProperties": false,
            "properties": view_properties(false)
        }),
    )
}

fn view_schema() -> Value {
    json!({
        "type": "object",
        "description": "Collection view definition. Calendar requires date_field; board group_by should be status/select/single actor; gallery uses card_cover.",
        "additionalProperties": false,
        "properties": view_properties(true),
        "required": ["type", "name"]
    })
}

fn view_properties(include_type_name: bool) -> Value {
    let mut properties = serde_json::Map::new();
    if include_type_name {
        properties.insert(
            "type".to_string(),
            json!({"type": "string", "enum": ["table", "board", "calendar", "list", "gallery"]}),
        );
        properties.insert("name".to_string(), json!({"type": "string"}));
    }
    properties.insert(
        "filter".to_string(),
        json!({"type": ["array", "null"], "items": filter_schema()}),
    );
    properties.insert(
        "sort".to_string(),
        json!({"type": ["array", "null"], "items": sort_schema()}),
    );
    properties.insert(
        "visible_fields".to_string(),
        json!({"type": ["array", "null"], "items": {"type": "string"}}),
    );
    properties.insert(
        "show_nested".to_string(),
        json!({"type": ["boolean", "null"]}),
    );
    properties.insert("group_by".to_string(), json!({"type": ["string", "null"], "description": "Board grouping field; prefer status, select, or single actor."}));
    properties.insert("date_field".to_string(), json!({"type": ["string", "null"], "description": "Calendar date column name. Required for calendar views."}));
    properties.insert(
        "color_field".to_string(),
        json!({"type": ["string", "null"]}),
    );
    properties.insert(
        "default_scope".to_string(),
        json!({"type": ["string", "null"]}),
    );
    properties.insert(
        "card_fields".to_string(),
        json!({"type": ["array", "null"], "items": {"type": "string"}}),
    );
    properties.insert("density".to_string(), json!({"type": ["string", "null"]}));
    properties.insert("card_cover".to_string(), json!({"type": ["array", "null"], "items": {"type": "string"}, "description": "Gallery cover source fields."}));
    properties.insert("cover_fit".to_string(), json!({"type": ["string", "null"]}));
    properties.insert(
        "cover_aspect".to_string(),
        json!({"type": ["string", "null"]}),
    );
    properties.insert("size".to_string(), json!({"type": ["string", "null"]}));
    Value::Object(properties)
}

fn list_actors_output_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "actors": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "email": { "type": "string", "description": "Canonical email value to write into actor fields." },
                        "name": { "type": "string" },
                        "lastCommitAt": { "type": ["integer", "null"], "description": "Unix timestamp from Git author history." },
                        "commitCount": { "type": "integer", "minimum": 0 },
                        "isMe": { "type": "boolean" }
                    },
                    "required": ["email", "name", "lastCommitAt", "commitCount", "isMe"]
                }
            }
        },
        "required": ["actors"]
    })
}

fn list_agent_actors_output_schema() -> Value {
    let nullable_string = json!({ "type": ["string", "null"] });
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "spaceId": { "type": "string", "description": "The requested Space." },
            "agents": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "reference": {
                            "type": "string",
                            "pattern": "^agent:[0-9a-hjkmnp-tv-z]{26}$",
                            "description": "Value to pass as action.executor of a run_agent Routine action."
                        },
                        "name": { "type": "string" },
                        "description": nullable_string,
                        "ownerSpaceId": { "type": "string", "description": "Space whose catalog defines the agent: the requested Space or \"root\"." },
                        "binding": {
                            "oneOf": [
                                {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": {
                                        "kind": { "const": "agent" },
                                        "agent": { "type": "string", "description": "Agent id, such as codex or claude-code; an id this version does not know is an unavailable binding." },
                                        "settings": {
                                            "type": "array",
                                            "description": "Values of the agent's settings as the agent names them, each setting at most once; a setting left out runs with the agent's native default.",
                                            "items": {
                                                "type": "object",
                                                "additionalProperties": false,
                                                "properties": {
                                                    "setting": { "type": "string" },
                                                    "value": { "type": "string" }
                                                },
                                                "required": ["setting", "value"]
                                            }
                                        }
                                    },
                                    "required": ["kind", "agent", "settings"]
                                },
                                {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": {
                                        "kind": { "const": "participant", "description": "The participant's agent: each device runs it with its own default agent." }
                                    },
                                    "required": ["kind"]
                                }
                            ]
                        }
                    },
                    "required": ["reference", "name", "description", "ownerSpaceId", "binding"]
                }
            },
            "diagnostics": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "code": { "type": "string", "description": "catalog_unavailable or ambiguous_actor_id." },
                        "ownerSpaceId": { "type": "string" },
                        "reference": nullable_string,
                        "message": { "type": "string" }
                    },
                    "required": ["code", "ownerSpaceId", "reference", "message"]
                }
            }
        },
        "required": ["spaceId", "agents", "diagnostics"]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mutation_names_what_it_changes_by_its_own_arguments() {
        // Order, Routine launches and App process control change no Page,
        // Collection or file; a created Space or Project lies outside the
        // Space a call addresses, so its files are not named relative to it.
        let without_objects = [
            "run_routine",
            "control_app",
            "reorder_content",
            "reorder_spaces",
            "create_space",
            "create_project",
        ];
        for definition in definitions() {
            let mutating = annotations_are_mutating(definition.annotations.as_ref());
            let names_objects = mutating && !without_objects.contains(&definition.name);
            assert_eq!(
                !definition.changes.is_empty(),
                names_objects,
                "{} records what it changes exactly when it changes a named object",
                definition.name
            );
            for object in definition.changes {
                assert!(object.argument.is_some() || object.result.is_some());
                if let Some(argument) = object.argument {
                    let name = argument.pointer.trim_start_matches('/');
                    assert!(
                        definition.input_schema["properties"].get(name).is_some(),
                        "{} has no argument {name}",
                        definition.name
                    );
                }
            }
        }
        assert_eq!(project_changes("read_page"), None);
        assert_eq!(project_changes("unknown"), None);
        assert_eq!(project_changes("run_routine"), Some(&[][..]));
    }

    #[test]
    fn a_changed_object_is_named_by_its_result_or_its_arguments() {
        let [page] = project_changes("update_page_metadata").unwrap() else {
            panic!("one object");
        };
        assert_eq!(page.change, ObjectChange::Modified);
        assert_eq!(
            page.in_arguments(&json!({ "path": "notes/Old.md", "title": "New" })),
            Some("notes/Old.md".into())
        );
        assert_eq!(
            page.in_result(&json!({ "page": { "path": "notes/New.md" } })),
            Some("notes/New.md".into())
        );
        assert_eq!(page.in_result(&json!({ "changedPaths": [] })), None);

        let [readme] = project_changes("write_collection_readme").unwrap() else {
            panic!("one object");
        };
        assert_eq!(
            readme.in_arguments(&json!({ "collectionPath": "tasks/" })),
            Some("tasks/README.md".into())
        );
        let [created] = project_changes("create_page").unwrap() else {
            panic!("one object");
        };
        assert_eq!(
            created.in_arguments(&json!({ "parentPath": "notes", "title": "A" })),
            None
        );
        assert_eq!(created.change, ObjectChange::Created);
    }

    #[test]
    fn definitions_publish_canonical_page_and_collection_item_delete_tools() {
        let names = definitions()
            .into_iter()
            .map(|definition| definition.name)
            .collect::<Vec<_>>();
        assert!(names.contains(&"delete_page"));
        assert!(names.contains(&"delete_collection_item"));
        assert!(names.contains(&"list_actors"));
        assert!(!names.iter().any(|name| name.ends_with("_entry")));
    }

    #[test]
    fn routine_tools_have_strict_explicit_owner_schemas_and_exact_annotations() {
        let definitions = definitions();
        let routine_definitions = definitions
            .iter()
            .filter(|definition| definition.name.contains("routine"))
            .collect::<Vec<_>>();
        assert_eq!(
            routine_definitions
                .iter()
                .map(|definition| definition.name)
                .collect::<Vec<_>>(),
            vec![
                "list_routines",
                "get_routine",
                "create_routine",
                "update_routine",
                "delete_routine",
                "run_routine"
            ]
        );
        for definition in &routine_definitions {
            assert_eq!(definition.input_schema["type"], "object");
            assert_eq!(definition.input_schema["additionalProperties"], false);
            assert_eq!(
                definition.input_schema["properties"]["spaceId"]["type"],
                "string"
            );
            assert!(definition.output_schema.is_none());
        }
        let list = definitions
            .iter()
            .find(|definition| definition.name == "list_routines")
            .unwrap();
        assert_eq!(list.input_schema["required"], json!(["spaceId"]));
        assert_eq!(list.input_schema["properties"]["limit"]["maximum"], 200);
        let get = definitions
            .iter()
            .find(|definition| definition.name == "get_routine")
            .unwrap();
        assert_eq!(
            get.input_schema["required"],
            json!(["spaceId", "routineId"])
        );
        for name in ["list_routines", "get_routine"] {
            let annotations = definitions
                .iter()
                .find(|definition| definition.name == name)
                .unwrap()
                .annotations
                .as_ref()
                .unwrap();
            assert_eq!(annotations.read_only_hint, Some(true));
            assert_eq!(annotations.destructive_hint, Some(false));
            assert_eq!(annotations.idempotent_hint, Some(true));
            assert_eq!(annotations.open_world_hint, Some(false));
        }
        for name in ["create_routine", "update_routine", "delete_routine"] {
            let definition = definitions
                .iter()
                .find(|definition| definition.name == name)
                .unwrap();
            let annotations = definition.annotations.as_ref().unwrap();
            assert_eq!(annotations.read_only_hint, Some(false));
            assert_eq!(annotations.destructive_hint, Some(name == "delete_routine"));
            assert_eq!(annotations.idempotent_hint, Some(false));
            assert_eq!(annotations.open_world_hint, Some(false));
        }
        let run = definitions
            .iter()
            .find(|definition| definition.name == "run_routine")
            .unwrap();
        let annotations = run.annotations.as_ref().unwrap();
        assert_eq!(annotations.read_only_hint, Some(false));
        assert_eq!(annotations.destructive_hint, Some(true));
        assert_eq!(annotations.idempotent_hint, Some(false));
        assert_eq!(annotations.open_world_hint, Some(true));
        assert_eq!(
            run.input_schema["required"],
            json!(["spaceId", "routineId", "expectedFingerprint"])
        );
        let create = definitions
            .iter()
            .find(|definition| definition.name == "create_routine")
            .unwrap();
        assert_eq!(
            create.input_schema["required"],
            json!(["spaceId", "definition"])
        );
        assert_eq!(
            create.input_schema["properties"]["definition"]["additionalProperties"],
            false
        );
        assert_eq!(
            create.input_schema["properties"]["definition"]["required"],
            json!(["name", "trigger", "action", "body"])
        );
        let update = definitions
            .iter()
            .find(|definition| definition.name == "update_routine")
            .unwrap();
        assert_eq!(
            update.input_schema["required"],
            json!(["spaceId", "routineId", "expectedFingerprint", "definition"])
        );
        let delete = definitions
            .iter()
            .find(|definition| definition.name == "delete_routine")
            .unwrap();
        assert_eq!(
            delete.input_schema["required"],
            json!(["spaceId", "routineId", "expectedFingerprint"])
        );
        assert!(guide_text().contains("Never address or edit raw .routines"));
        assert!(guide_text().contains("confirmAutomaticExecution=true"));
        assert!(guide_text().contains("Use run_routine only"));
        assert!(guide_text().contains("served only through the running Svode desktop app"));
    }

    #[test]
    fn guide_and_skill_state_the_git_rules_in_the_same_words() {
        assert!(guide_text().contains(GIT_RULES));
        for rule in [
            "The Svode app commits and syncs the project",
            "explicit request from the user in the current conversation",
            "`commit --amend`",
            "`checkout` or `switch` of branches",
            "integrate with merge, not rebase",
            "never force-push or rewrite published history",
            "(`--no-verify`)",
            "never change Git config",
            "do not delete branches or tags unless asked",
            "add files by explicit paths",
            "change only the listed files",
            "keep what each side added unless the user decided otherwise",
            "valid and free of conflict markers",
            "finish a merge with a commit that adds the resolved files by explicit paths",
            "continue or abort another operation as the user asked",
            "do not publish: Svode pushes",
            "Do not edit `.svode/order.json` or the pointers of child Spaces",
        ] {
            assert!(GIT_RULES.contains(rule), "missing rule: {rule}");
        }
        // The scope revised on 2026-11-07: the repositories of the project
        // only; a nested repository that is not a Space keeps its own rules.
        assert!(GIT_RULES.contains(
            "These rules apply in the repositories of the Svode project: its root and its Spaces."
        ));
        assert!(GIT_RULES.contains("In a nested repository that is not a Space"));
        assert!(GIT_RULES.contains("work by the rules of that repository"));
        // The rule revised on 2026-10-29: the agent finishes the merge itself.
        assert!(!GIT_RULES.contains("do not stage"));

        let skill = include_str!("../../../plugins/svode/skills/svode/SKILL.md");
        let mut rules = GIT_RULES.lines();
        assert_eq!(rules.next(), Some("Git in a Svode project:"));
        assert!(skill.contains("## Git in a Svode project\n"));
        for rule in rules {
            assert!(skill.contains(rule), "skill misses the rule: {rule}");
        }
        assert!(!skill.contains("commit only when the user asks"));
    }

    #[test]
    fn git_status_definition_and_guide_describe_the_list_limit() {
        let definitions = definitions();
        let status = definitions
            .iter()
            .find(|definition| definition.name == "get_git_status")
            .unwrap();
        let description = status.description;
        for part in ["20000", "totalFiles", "omittedFiles", "30 seconds"] {
            assert!(description.contains(part), "{part}");
        }
        assert!(guide_text().contains("omittedFiles above 0 means the list is partial"));
    }

    #[test]
    fn definitions_publish_managed_structural_and_integrity_tools() {
        let definitions = definitions();
        let names = definitions
            .iter()
            .map(|definition| definition.name)
            .collect::<Vec<_>>();
        for name in [
            "rename_content",
            "move_content",
            "reorder_content",
            "reorder_spaces",
            "convert_page_to_leaf",
            "convert_to_collection",
            "validate_collection_integrity",
        ] {
            assert!(names.contains(&name), "missing {name}");
        }
        let integrity = definitions
            .iter()
            .find(|definition| definition.name == "validate_collection_integrity")
            .expect("integrity definition");
        assert_eq!(
            integrity.annotations.as_ref().unwrap().read_only_hint,
            Some(true)
        );
        let conversion = definitions
            .iter()
            .find(|definition| definition.name == "convert_to_collection")
            .expect("collection conversion definition");
        assert!(
            conversion
                .description
                .contains("managed structural backend")
        );
        assert!(guide_text().contains("Structural work and integrity"));
    }

    #[test]
    fn rename_guidance_routes_pages_and_collections_to_a_title_change() {
        let definitions = definitions();
        let description = |name: &str| {
            definitions
                .iter()
                .find(|definition| definition.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
                .description
        };
        for name in [
            "update_page_metadata",
            "update_collection_item_metadata",
            "update_collection_item_fields",
            "update_collection_metadata",
        ] {
            let text = description(name);
            assert!(text.contains("is how to rename"), "{name}");
            assert!(text.contains("rewrites links"), "{name}");
            assert!(text.contains("filename_rename_collision"), "{name}");
            assert!(text.contains("filename_rename_deferred"), "{name}");
        }
        for name in ["write_page", "write_collection_readme"] {
            assert!(
                description(name).contains("A title string also renames"),
                "{name}"
            );
        }
        for name in ["update_space_metadata", "write_space_readme"] {
            assert!(
                description(name).contains("never renames the Space"),
                "{name}"
            );
        }
        for name in ["rename_content", "move_content"] {
            assert!(description(name).contains("changes nothing"), "{name}");
        }
        assert!(description("move_content").contains("PAGE_WRITE_RECOVERY_FAILED"));
        let move_content = description("move_content");
        for phrase in [
            "a leaf Page",
            "becomes a folder Page",
            "becomes a leaf again",
            "convertedParents",
            "FILE_NOT_FOUND",
            "UNSUPPORTED_MOVE_PARENT",
            "FILE_ALREADY_EXISTS",
        ] {
            assert!(move_content.contains(phrase), "{phrase}");
        }
        let rename_content = description("rename_content");
        assert!(rename_content.contains("Rename a folder without a title"));
        assert!(rename_content.contains("change its title"));
        // DF-260 R5: a Collection without a README is renamed by path, only
        // one with a README is a TITLE_RENAME_REQUIRED target.
        assert!(
            rename_content
                .contains("a Collection without a README has no title and is renamed this way too")
        );
        assert!(rename_content.contains(
            "A Page, Collection item, or Collection with a README is named by its title"
        ));
        assert!(!rename_content.contains("A Page, Collection item, or Collection is named"));
        assert!(
            description("update_collection_metadata")
                .contains("A Collection without a README has no title and is refused with FILE_NOT_FOUND: rename it by path with rename_content")
        );
        for code in [
            "TITLE_RENAME_REQUIRED",
            "UNSUPPORTED_RENAME_TARGET",
            "FILE_ALREADY_EXISTS",
        ] {
            assert!(rename_content.contains(code), "{code}");
        }

        let guide = guide_text();
        assert!(guide.contains("Renaming a Page"));
        assert!(guide.contains("never renames the Space"));
        assert!(guide.contains("use rename_content only for a folder without a title, including a Collection without a README"));
        assert!(guide.contains("rename_content renames only a folder without a title"));
        assert!(
            guide.contains(
                "A Collection without a README has no title: rename it with rename_content"
            )
        );
        assert!(guide.contains("a Collection with a README means changing its title"));
        assert!(guide.contains(
            "refuses a Page, Collection item, or Collection with a README with TITLE_RENAME_REQUIRED"
        ));
        assert!(
            !guide.contains(
                "refuses a Page, Collection item, or Collection with TITLE_RENAME_REQUIRED"
            )
        );
        assert!(guide.contains("rename_content and move_content apply all their effects or none"));
        assert!(guide.contains("TITLE_RENAME_REQUIRED"));
        assert!(guide.contains("UNSUPPORTED_RENAME_TARGET"));
        assert!(guide.contains("move_content moves under a folder, Collection, folder Page"));
        assert!(guide.contains("becomes a leaf again, in the same operation"));
        assert!(guide.contains("UNSUPPORTED_MOVE_PARENT"));
        assert!(guide.contains("PATH_IN_OTHER_SPACE"));
        assert!(guide.contains("Collection columns and views) fails with PATH_IN_OTHER_SPACE"));
        for name in [
            "write_page",
            "write_collection_readme",
            "update_collection_item_body",
            "rename_content",
            "move_content",
            "add_collection_column",
            "update_collection_column",
            "delete_collection_column",
            "add_collection_view",
            "update_collection_view",
            "delete_collection_view",
        ] {
            assert!(description(name).contains("PATH_IN_OTHER_SPACE"), "{name}");
        }
        assert!(!guide.contains("keeps the old title"));
        assert!(!guide.contains("structural Page moves/renames"));
    }

    #[test]
    fn definitions_publish_managed_asset_import_contract() {
        let definition = definitions()
            .into_iter()
            .find(|definition| definition.name == "import_asset")
            .expect("import_asset definition");
        assert_eq!(
            definition.input_schema["required"],
            json!(["contentPath", "sourcePath"])
        );
        assert!(definition.description.contains("contentPath"));
        assert!(definition.description.contains("attachmentPath"));
        assert!(definition.description.contains("markdownUrl"));
        assert!(!definition.description.contains("assetPath"));
        assert!(guide_text().contains("Managed colocated attachments"));
        assert!(guide_text().contains("read-compatibility pool"));
        assert!(guide_text().contains("AGENTS.md"));
    }

    #[test]
    fn knowledge_tools_are_bounded_read_only_and_publish_strict_schemas() {
        let definitions = definitions();
        let knowledge_names = [
            "search_knowledge",
            "get_knowledge_node",
            "get_knowledge_neighbors",
            "get_related_context",
            "get_knowledge_status",
        ];
        for name in knowledge_names {
            let definition = definitions
                .iter()
                .find(|definition| definition.name == name)
                .unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(
                definition.annotations.as_ref().unwrap().read_only_hint,
                Some(true),
                "{name} must stay read-only"
            );
            assert_eq!(definition.input_schema["type"], "object");
            assert_eq!(definition.input_schema["additionalProperties"], false);
            assert_eq!(
                definition.input_schema["properties"]["scope"]["enum"],
                json!(["space", "project", null])
            );
            assert!(definition.output_schema.is_none());
            assert_eq!(is_mutating_tool(name), Some(false));
        }

        let search = definitions
            .iter()
            .find(|definition| definition.name == "search_knowledge")
            .unwrap();
        assert_eq!(search.input_schema["properties"]["limit"]["maximum"], 50);
        let neighbors = definitions
            .iter()
            .find(|definition| definition.name == "get_knowledge_neighbors")
            .unwrap();
        assert_eq!(
            neighbors.input_schema["properties"]["limit"]["maximum"],
            100
        );
        let related = definitions
            .iter()
            .find(|definition| definition.name == "get_related_context")
            .unwrap();
        assert_eq!(
            related.input_schema["properties"]["textBudget"]["maximum"],
            16_000
        );
        assert!(!definitions.iter().any(|definition| {
            matches!(
                definition.name,
                "rebuild_knowledge"
                    | "mutate_knowledge"
                    | "get_knowledge_path"
                    | "explain_knowledge_connection"
            )
        }));
    }

    #[test]
    fn definitions_do_not_emit_empty_output_schemas() {
        for definition in definitions() {
            assert_ne!(
                definition.output_schema,
                Some(obj(vec![])),
                "{}",
                definition.name
            );
        }
    }

    #[test]
    fn app_manifest_validation_contract_is_read_only_and_self_contained() {
        let definition = definitions()
            .into_iter()
            .find(|definition| definition.name == "validate_app_manifest")
            .expect("validate_app_manifest definition");

        assert_eq!(is_mutating_tool(definition.name), Some(false));
        assert_eq!(
            definition.input_schema["properties"]["yaml"]["maxLength"],
            65_536
        );
        assert_eq!(
            definition.output_schema.as_ref().unwrap()["required"],
            json!(["valid", "runtimeType", "settingsReferences", "diagnostics"])
        );
        assert!(definition.description.contains("does not write files"));
        assert!(guide_text().contains("Apps authoring:"));
        assert!(guide_text().contains("$${NAME}"));
        assert!(guide_text().contains("OS Keychain"));
    }

    #[test]
    fn guide_and_skill_describe_the_app_page_theme() {
        let guide = guide_text();
        let authoring = &guide[guide
            .find("Apps authoring:")
            .expect("Apps authoring section")..];
        let authoring = &authoring[..authoring.find("\n\n").unwrap_or(authoring.len())];
        let theme = authoring
            .lines()
            .find(|line| line.starts_with("- Theme:"))
            .expect("the theme rule of an App page");
        for part in [
            "static, process or url App",
            "effective Svode theme in `prefers-color-scheme`",
            "without a reload",
            "`change` event of `matchMedia(\"(prefers-color-scheme: dark)\")`",
            "Svode adds no `data-theme`, `color-scheme` or URL parameter",
        ] {
            assert!(theme.contains(part), "the theme rule misses {part}");
        }

        let skill = include_str!("../../../plugins/svode/skills/svode/SKILL.md");
        let section = &skill[skill.find("## Apps\n").expect("Apps section of the skill")..];
        let section = &section[..section[1..]
            .find("\n## ")
            .map_or(section.len(), |end| end + 1)];
        assert!(section.contains("light or dark Svode theme is in the guide"));
        // The skill points to the rule instead of repeating it.
        for detail in [
            "prefers-color-scheme",
            "matchMedia",
            "data-theme",
            "color-scheme",
        ] {
            assert!(!skill.contains(detail), "the skill repeats {detail}");
        }
    }

    #[test]
    fn guide_and_skill_describe_apps_for_agents() {
        let guide = guide_text();
        let apps = &guide[guide
            .find("Apps for agents:")
            .expect("Apps for agents section")..];
        for name in [
            "list_apps",
            "get_app",
            "`svode app list`",
            "`svode app show <owner>`",
            "get_app_status",
            "control_app",
            "rerun_setup",
        ] {
            assert!(apps.contains(name), "the Apps section misses {name}");
        }
        assert!(apps.contains(&format!(
            "A body over {} bytes",
            svode_core::apps::catalog::APP_README_TEXT_LIMIT_BYTES
        )));
        assert!(apps.contains("with or without the desktop app"));
        assert!(apps.contains("served only through the running Svode desktop app"));
        assert!(apps.contains("`svode-mcp --project` and the `svode` CLI have neither"));
        assert!(apps.contains("An App's README is where its author tells agents"));
        assert!(apps.contains("When you create an App, describe in its README"));
        assert!(apps.contains("Author loop of a process App"));
        assert!(apps.contains("Svode does not install, register or proxy"));
        for code in [
            "NOT_AN_APP",
            "APP_MANIFEST_INVALID",
            "APP_RUNTIME_WITHOUT_PROCESS",
            "APP_PROJECT_NOT_OPEN",
            "APP_VARIABLES_BLOCKED",
            "APP_LAUNCH_FAILED",
        ] {
            assert!(apps.contains(code), "the Apps section misses {code}");
        }

        let skill = include_str!("../../../plugins/svode/skills/svode/SKILL.md");
        let section = &skill[skill.find("## Apps\n").expect("Apps section of the skill")..];
        let section = &section[..section[1..]
            .find("\n## ")
            .map_or(section.len(), |end| end + 1)];
        for pointer in [
            "`svode app list`",
            "`svode app show <owner>`",
            "`list_apps`",
            "`get_app`",
            "`get_app_status`",
            "`control_app`",
            "When you create an App, describe in its README how an agent works with it.",
            "Svode does not install or register it",
            "in the guide",
        ] {
            assert!(section.contains(pointer), "the skill misses {pointer}");
        }
        // The skill points to the guide instead of repeating its contract.
        for detail in ["16384", "rerun_setup", "APP_", "publicRoot", "truncated"] {
            assert!(!skill.contains(detail), "the skill repeats {detail}");
        }

        let plugin: Value =
            serde_json::from_str(include_str!("../../../plugins/svode/plugin.json")).unwrap();
        assert!(plugin["description"].as_str().unwrap().contains("Apps"));
    }

    #[test]
    fn guide_and_skill_describe_project_and_space_creation() {
        let guide = guide_text();
        let section = &guide[guide
            .find("Projects and Spaces:")
            .expect("Projects and Spaces section")..];
        let section = &section[..section.find("\n\n").unwrap_or(section.len())];
        for part in [
            // Both capabilities, their commands and modes.
            "create_space",
            "create_project",
            "`svode space create <folder> --name <name> [--git-type inline|independent|submodule]`",
            "`svode project create <path> [--name <name>]`",
            "in MCP an absolute path",
            "with or without the desktop app",
            "never write `.svode/` yourself",
            // When a Space, a Page or folder, or a Collection.
            "own audience, access or sync boundary, Routine owner or README context",
            "A part of the same work is a Page or a folder; repeated records are a Collection",
            // The three Git types, their consequences and no type outside Git.
            "inline (default): a folder in the root repository",
            "In a project without Git it is created without Git effects",
            "excluded from the root by a `.gitignore` line, without a remote",
            "members do not get its content until a remote is set in Svode Desktop",
            "The gitlink appears in the root after the first commit of the Space",
            "the new repository commits manually",
            "no Space type outside Git: the closest is independent",
            // The choice of the type.
            "Choose inline by default",
            "different circle of access, not by its topic",
            "independent for closed content",
            "When in doubt, ask the user",
            "neither delete a Space nor turn an inline Space into a separate repository",
            // Clone of a content repository, a code repository is no Space.
            "(New space → Clone)",
            "submodule never attaches an existing repository",
            "A code repository with its own process",
            "is never made a Space, neither by clone in Svode Desktop nor as a submodule",
            "an ordinary clone in a folder that the root `.gitignore` excludes",
            // Project or Space, the widest root, existing repositories.
            "inside a project create a Space (PROJECT_NESTED points there)",
            "best in the directory of this session",
            "widest level of the user's work",
            "Spaces do not nest",
            "Do it without asking only in the user's own repository",
            "repositories[].upstream",
            "ask the user first",
            "Open folder",
            // Commits, settings, the session.
            "Creation never commits",
            "commit.by \"desktop\"",
            "commit.by \"manual\"",
            "Svode Desktop → Settings → Git / Storage",
            "session.addressesCreatedProject",
            "a session that already had a project keeps it",
            "session.hint",
        ] {
            assert!(section.contains(part), "the creation section misses {part}");
        }
        assert!(section.contains(crate::tools::creation::SETTINGS_LOCATION));
        for code in [
            "INVALID_PATH",
            "FILE_ALREADY_EXISTS",
            "PROJECT_ALREADY_EXISTS",
            "PROJECT_NESTED",
            "PATH_NOT_ACCESSIBLE",
            "GIT_NOT_FOUND",
            "REPOSITORY_ACCESS_DENIED",
            "SOURCE_BUSY",
            "INVALID_PROJECT_CONFIG",
        ] {
            assert!(
                section.contains(&format!("{code} (")),
                "the creation section misses the recovery of {code}"
            );
        }

        let skill = include_str!("../../../plugins/svode/skills/svode/SKILL.md");
        let description = skill
            .lines()
            .find_map(|line| line.strip_prefix("description: "))
            .expect("skill description");
        assert!(description.contains("start a Svode project or add a Space"));
        let rule = &skill[skill
            .find("## Projects and Spaces\n")
            .expect("Projects and Spaces section of the skill")..];
        let rule = &rule[..rule[1..].find("\n## ").map_or(rule.len(), |end| end + 1)];
        for pointer in [
            "`svode project create <path>`",
            "`svode space create <folder> --name <name>`",
            "`create_project`",
            "`create_space`",
            "never write `.svode/` yourself",
            "Read the guide",
        ] {
            assert!(rule.contains(pointer), "the skill misses {pointer}");
        }
        // The skill points to the guide instead of repeating the choice.
        for detail in [
            "independent",
            "submodule",
            "inline",
            "PROJECT_NESTED",
            "Clone",
            "upstream",
            "circle of access",
        ] {
            assert!(!skill.contains(detail), "the skill repeats {detail}");
        }
    }

    #[test]
    fn app_list_and_description_are_read_only_and_name_the_readme_limit() {
        let find = |name: &str| {
            definitions()
                .into_iter()
                .find(|definition| definition.name == name)
                .unwrap_or_else(|| panic!("{name} definition"))
        };
        let list = find("list_apps");
        let get = find("get_app");
        for definition in [&list, &get] {
            assert_eq!(is_mutating_tool(definition.name), Some(false));
            assert!(
                definition
                    .description
                    .contains("does not launch setup/start")
            );
            assert!(definition.description.contains("Variable/Secret values"));
        }
        assert_eq!(
            list.output_schema.as_ref().unwrap()["properties"]["apps"]["items"]["required"],
            json!([
                "ownerPath",
                "runtimeType",
                "valid",
                "diagnosticCount",
                "hasReadme"
            ])
        );
        assert_eq!(get.input_schema["required"], json!(["ownerPath"]));
        let limit = svode_core::apps::catalog::APP_README_TEXT_LIMIT_BYTES.to_string();
        assert!(get.description.contains(&limit));
        let readme = &get.output_schema.as_ref().unwrap()["properties"]["readme"]["anyOf"][0];
        assert!(
            readme["properties"]["body"]["description"]
                .as_str()
                .unwrap()
                .contains(&limit)
        );
    }

    #[test]
    fn app_process_tools_read_without_effects_and_mark_control_high_risk() {
        let definitions = definitions();
        let find = |name: &str| {
            definitions
                .iter()
                .find(|definition| definition.name == name)
                .unwrap()
        };
        let status = find("get_app_status");
        assert_eq!(is_mutating_tool(status.name), Some(false));
        assert_eq!(status.input_schema["required"], json!(["ownerPath"]));
        assert_eq!(status.input_schema["additionalProperties"], false);
        assert!(status.description.contains("never launches the App"));

        let control = find("control_app");
        let annotations = control.annotations.as_ref().unwrap();
        assert_eq!(annotations.read_only_hint, Some(false));
        assert_eq!(annotations.destructive_hint, Some(true));
        assert_eq!(annotations.idempotent_hint, Some(false));
        assert_eq!(annotations.open_world_hint, Some(true));
        assert_eq!(
            control.input_schema["required"],
            json!(["ownerPath", "action"])
        );
        assert_eq!(
            control.input_schema["properties"]["action"]["enum"],
            json!(["start", "restart", "stop", "rerun_setup"])
        );
        assert_eq!(project_changes("control_app"), Some(&[][..]));
    }

    #[test]
    fn every_public_tool_has_an_access_classification() {
        let classified_writes = definitions()
            .into_iter()
            .filter(|definition| is_mutating_tool(definition.name) == Some(true))
            .map(|definition| definition.name)
            .collect::<Vec<_>>();
        assert_eq!(
            classified_writes,
            vec![
                "write_page",
                "create_page",
                "update_page_metadata",
                "delete_page",
                "write_space_readme",
                "update_space_metadata",
                "write_collection_readme",
                "update_collection_metadata",
                "import_asset",
                "create_collection",
                "convert_to_collection",
                "create_routine",
                "update_routine",
                "delete_routine",
                "run_routine",
                "control_app",
                "create_collection_template",
                "update_collection_item_fields",
                "update_collection_item_body",
                "update_collection_item_metadata",
                "delete_collection_item",
                "delete_collection",
                "rename_content",
                "move_content",
                "reorder_content",
                "reorder_spaces",
                "create_space",
                "create_project",
                "convert_page_to_leaf",
                "add_collection_column",
                "update_collection_column",
                "delete_collection_column",
                "add_collection_view",
                "update_collection_view",
                "delete_collection_view",
            ]
        );
        assert!(annotations_are_mutating(None));
        assert!(annotations_are_mutating(Some(&write_ann(false, None))));
        assert!(!annotations_are_mutating(Some(&read_only_ann())));
        assert_eq!(is_mutating_tool("list_spaces"), Some(false));
        assert_eq!(is_mutating_tool("write_page"), Some(true));
        assert_eq!(is_mutating_tool("unknown"), None);
    }

    #[test]
    fn public_collection_contract_does_not_advertise_legacy_document_label() {
        let definitions = definitions();
        let definition = definitions
            .iter()
            .find(|definition| definition.name == "create_collection")
            .expect("create_collection definition");
        assert!(
            definition.input_schema["properties"]
                .get("documentLabel")
                .is_none()
        );
        assert_eq!(
            definition.input_schema["additionalProperties"],
            json!(false)
        );
        assert_eq!(
            definition.input_schema["required"],
            json!(["parentPath", "title"])
        );
        let delete_definition = definitions
            .iter()
            .find(|definition| definition.name == "delete_collection_view")
            .expect("delete_collection_view definition");
        assert!(!delete_definition.description.contains("Document tab"));
        assert!(!guide_text().contains("document label"));
    }

    #[test]
    fn public_page_contract_has_no_legacy_document_or_generic_entry_aliases() {
        let definitions = definitions();
        let names = definitions
            .iter()
            .map(|definition| definition.name)
            .collect::<Vec<_>>();
        for canonical in [
            "list_pages",
            "read_page",
            "write_page",
            "create_page",
            "update_page_metadata",
            "search_pages",
            "query_collection_items",
            "read_collection_item",
        ] {
            assert!(names.contains(&canonical), "missing {canonical}");
        }
        assert!(!names.iter().any(|name| name.contains("document")));
        assert!(!names.iter().any(|name| name.ends_with("_entry")));
        assert!(!names.contains(&"create_collection_item"));
        let create = definitions
            .iter()
            .find(|definition| definition.name == "create_page")
            .unwrap();
        assert_eq!(
            create.input_schema["required"],
            json!(["parentPath", "title"])
        );
        assert!(create.input_schema["properties"].get("path").is_none());
        assert!(create.input_schema["properties"].get("fields").is_none());
        assert!(
            create.input_schema["properties"]
                .get("properties")
                .is_some()
        );
        let knowledge = definitions
            .iter()
            .find(|definition| definition.name == "search_knowledge")
            .unwrap();
        assert_eq!(
            knowledge.input_schema["properties"]["nodeKinds"]["items"]["enum"],
            json!(["page", "collection", "agent_instruction", "skill"])
        );
        assert!(!guide_text().to_ascii_lowercase().contains("document"));
    }

    #[test]
    fn list_actors_has_matching_output_schema() {
        let definition = definitions()
            .into_iter()
            .find(|definition| definition.name == "list_actors")
            .expect("list_actors definition");
        assert!(definition.output_schema.is_some());
    }

    #[test]
    fn list_agent_actors_is_read_only_with_the_public_result_schema() {
        let definition = definitions()
            .into_iter()
            .find(|definition| definition.name == "list_agent_actors")
            .expect("list_agent_actors definition");
        assert_eq!(is_mutating_tool("list_agent_actors"), Some(false));
        assert_eq!(definition.input_schema["required"], json!(["spaceId"]));
        assert_eq!(
            definition.input_schema["properties"]["spaceId"]["type"],
            "string"
        );
        let output = definition.output_schema.expect("output schema");
        assert_eq!(
            output["required"],
            json!(["spaceId", "agents", "diagnostics"])
        );
        assert_eq!(
            output["properties"]["agents"]["items"]["required"],
            json!([
                "reference",
                "name",
                "description",
                "ownerSpaceId",
                "binding"
            ])
        );
        let binding = &output["properties"]["agents"]["items"]["properties"]["binding"]["oneOf"];
        assert_eq!(binding[0]["required"], json!(["kind", "agent", "settings"]));
        assert_eq!(binding[0]["properties"]["kind"]["const"], "agent");
        assert_eq!(
            binding[0]["properties"]["settings"]["items"]["required"],
            json!(["setting", "value"])
        );
        assert_eq!(binding[1]["required"], json!(["kind"]));
        assert_eq!(binding[1]["properties"]["kind"]["const"], "participant");
        let description = &definition.description;
        for absent in ["approvalMode", "\"mode\"", "defaultAgent"] {
            assert!(!output.to_string().contains(absent), "{absent}");
        }
        assert!(description.contains("no device-local approval mode, default agent"));
        assert_eq!(
            output["properties"]["diagnostics"]["items"]["required"],
            json!(["code", "ownerSpaceId", "reference", "message"])
        );
    }

    #[test]
    fn routine_executor_guidance_names_the_agent_actor_source() {
        let (_, definition) = routine_definition_req();
        let executor =
            definition["properties"]["action"]["oneOf"][0]["properties"]["executor"]["description"]
                .as_str()
                .expect("executor description");
        assert!(executor.contains("list_agent_actors"));
        assert!(executor.contains("Space of its Collection"));
        let guide = guide_text();
        assert!(guide.contains("call list_agent_actors with the same spaceId"));
        assert!(guide.contains("list_actors returns people for actor fields, never executors"));
        let list_actors = definitions()
            .into_iter()
            .find(|definition| definition.name == "list_actors")
            .unwrap();
        assert!(!list_actors.description.contains("executor"));
    }

    #[test]
    fn unique_id_next_schema_matches_backend_minimum() {
        assert_eq!(column_schema()["properties"]["next"]["minimum"], json!(1));
    }

    #[test]
    fn column_schema_publishes_boolean_as_the_only_two_state_type() {
        let schema = column_schema();
        let types = schema["properties"]["type"]["enum"]
            .as_array()
            .expect("column type enum");
        assert!(types.contains(&json!("boolean")));
        assert!(!types.contains(&json!("checkbox")));
        assert!(guide_text().contains("Values are JSON true/false"));
    }

    #[test]
    fn boolean_display_schema_and_guidance_preserve_value_semantics() {
        let display = &column_schema()["properties"]["display"];
        let values = display["enum"].as_array().expect("display enum");
        assert!(values.contains(&json!("checkbox")));
        assert!(values.contains(&json!("switch")));
        assert!(
            display["description"]
                .as_str()
                .expect("display description")
                .contains("JSON true/false/null")
        );

        let definitions = definitions();
        let add = definitions
            .iter()
            .find(|definition| definition.name == "add_collection_column")
            .expect("add_collection_column definition");
        assert!(add.description.contains("completion/confirmation"));
        assert!(add.description.contains("enabled/active"));
        assert!(add.description.contains("omit display"));

        let update = definitions
            .iter()
            .find(|definition| definition.name == "update_collection_column")
            .expect("update_collection_column definition");
        assert!(update.description.contains("preserve"));
        assert!(update.description.contains("explicitly asks"));

        let guide = guide_text();
        for guidance in [
            "completion, confirmation, verification, or consent",
            "enabled, active, published, available, or permission",
            "omit display",
            "preserve the existing display",
            "do not use string surrogates",
        ] {
            assert!(guide.contains(guidance), "missing guidance: {guidance}");
        }
    }

    #[test]
    fn column_schema_documents_relation_scope() {
        let relation_scope = &column_schema()["properties"]["relation_scope"];
        assert_eq!(relation_scope["anyOf"][1]["enum"], json!(["root"]));
        assert_eq!(
            relation_scope["anyOf"][2]["properties"]["type"]["enum"],
            json!(["space"])
        );
    }

    #[test]
    fn space_id_schema_documents_root_target() {
        let (_, schema) = space_id();
        let description = schema["description"].as_str().expect("description");
        assert!(description.contains("\"root\""));
        assert!(description.contains("active/default"));
    }

    #[test]
    fn cover_schema_requires_variant_specific_fields() {
        let (_, schema) = cover_opt("cover");
        let cover_schema = &schema["anyOf"][0];
        let variants = cover_schema["anyOf"].as_array().expect("cover variants");
        let color = variants
            .iter()
            .find(|variant| variant["properties"]["type"]["enum"] == json!(["color"]))
            .expect("color cover variant");
        let image = variants
            .iter()
            .find(|variant| variant["properties"]["type"]["enum"] == json!(["image"]))
            .expect("image cover variant");

        assert_eq!(color["required"], json!(["type", "value"]));
        assert_eq!(image["required"], json!(["type", "path"]));
    }
}
