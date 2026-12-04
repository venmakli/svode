use crate::error::AppError;
use crate::index;
use crate::index::IndexKey;
use crate::index::{IndexState, update::IndexUpdateState};
use crate::space::config::write_space_config;
use crate::space::types::SpaceConfig;
use pages::{restore_page_file_shared, validate_project_links, write_page_body_shared};
use sqlx::SqlitePool;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use svode_core::collections::engine::ItemFieldBatchIntent;
use svode_core::collections::engine::{
    self as engine, CollectionSchema, Column, PropertyOption, PropertyType, View,
};
use svode_core::content_tree::policy::TreeIgnorePolicy;
use svode_core::content_tree::reorder_content;
use svode_core::git::autocommit::{AutocommitService, StructuralOp};
use svode_core::page::store::{self, Page};
use svode_core::page::templates;
use svode_core::page::{fields::PageFieldUpdate, nonce::WriteNonceRegistry};
use svode_core::space_config::TreeSpaceConfig;
use svode_runtime::collections::read;
use svode_runtime::pages::PageRead;
use svode_runtime::pages::{operations_host as pages, structural, writes};
use tempfile::TempDir;

fn updates() -> &'static IndexUpdateState {
    crate::index::update::test_update_state()
}

/// Changes a Page title through the production field update path.
async fn update_title(
    space: &Path,
    path: &str,
    title: &str,
    project: Option<&Path>,
    index_state: &IndexState,
    nonces: &WriteNonceRegistry,
) -> Result<Page, AppError> {
    let values =
        std::collections::BTreeMap::from([("title".to_string(), serde_json::json!(title))]);
    let space_str = space.to_string_lossy().into_owned();
    let project = project.map(|project| project.to_string_lossy().into_owned());
    writes::update_fields(
        PageFieldUpdate {
            space: &space_str,
            path,
            project: project.as_deref(),
            values: &values,
            intent: ItemFieldBatchIntent::Literal,
        },
        &index_state.core,
        updates().core(),
        nonces,
        None,
        |mut paths| {
            paths.push(space.to_path_buf());
            async move { Ok(paths) }
        },
    )
    .await
    .map(|outcome| outcome.page)
}

#[tokio::test]
async fn collection_create_is_one_structural_action_under_a_leaf_parent() {
    let tmp = TempDir::new().unwrap();
    svode_core::project::scaffold::scaffold(
        tmp.path(),
        "Test",
        "",
        "",
        svode_core::project::scaffold::Storage::Inherited,
    )
    .unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    std::fs::write(
        tmp.path().join("Parent.md"),
        "---\ntitle: Parent\n---\nParent body",
    )
    .unwrap();
    let root = tmp.path().to_string_lossy().into_owned();
    let outcome = structural::create_collection(
        structural::CollectionCreate {
            space: root.clone(),
            parent_path: Some("Parent.md".into()),
            title: "Tasks".into(),
            body: Some("Owner body".into()),
            icon: None,
            description: None,
            cover: None,
            schema: engine::default_collection_schema(),
            allocate_unique_title: false,
            project: None,
        },
        &IndexState::new().core,
        updates().core(),
        None,
        |paths| async move { Ok(paths) },
    )
    .await
    .unwrap();

    assert_eq!(outcome.collection_path, "Parent/Tasks");
    assert_eq!(outcome.collection.path, "Parent/Tasks/README.md");
    assert_eq!(outcome.collection.body, "Owner body");
    assert!(tmp.path().join("Parent/Tasks/schema.yaml").is_file());
    assert!(!tmp.path().join("Parent.md").exists());
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("Parent/README.md")).unwrap(),
        "---\ntitle: Parent\n---\nParent body"
    );
}

#[tokio::test]
async fn collection_create_with_a_unique_title_skips_a_folder_of_the_same_name() {
    let tmp = TempDir::new().unwrap();
    svode_core::project::scaffold::scaffold(
        tmp.path(),
        "Test",
        "",
        "",
        svode_core::project::scaffold::Storage::Inherited,
    )
    .unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    std::fs::create_dir_all(tmp.path().join("untitled")).unwrap();
    std::fs::write(tmp.path().join("untitled/Note.md"), "Kept\n").unwrap();
    let root = tmp.path().to_string_lossy().into_owned();
    let outcome = structural::create_collection(
        structural::CollectionCreate {
            space: root,
            parent_path: None,
            title: "Untitled".into(),
            body: None,
            icon: None,
            description: None,
            cover: None,
            schema: engine::default_collection_schema(),
            allocate_unique_title: true,
            project: None,
        },
        &IndexState::new().core,
        updates().core(),
        None,
        |paths| async move { Ok(paths) },
    )
    .await
    .unwrap();

    assert_eq!(outcome.collection_path, "Untitled-1");
    assert_eq!(outcome.collection.meta.title, "Untitled");
    assert!(
        outcome
            .collection
            .warnings
            .iter()
            .any(|warning| warning.kind == "filename_collision_allocated")
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("untitled/Note.md")).unwrap(),
        "Kept\n"
    );
    let siblings = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|item| item.unwrap().file_name().to_string_lossy().to_lowercase())
        .filter(|name| name == "untitled")
        .count();
    assert_eq!(siblings, 1);
}

#[tokio::test]
async fn collection_create_rejects_invalid_schema_before_source_effects() {
    let tmp = TempDir::new().unwrap();
    svode_core::project::scaffold::scaffold(
        tmp.path(),
        "Test",
        "",
        "",
        svode_core::project::scaffold::Storage::Inherited,
    )
    .unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    let schema: CollectionSchema = serde_norway::from_str(
        "columns:\n  - { name: Status, type: text }\n  - { name: Status, type: number }\nviews: []\n",
    )
    .unwrap();
    let root = tmp.path().to_string_lossy().into_owned();
    let result = structural::create_collection(
        structural::CollectionCreate {
            space: root,
            parent_path: None,
            title: "Tasks".into(),
            body: None,
            icon: None,
            description: None,
            cover: None,
            schema,
            allocate_unique_title: false,
            project: None,
        },
        &IndexState::new().core,
        updates().core(),
        None,
        |paths| async move { Ok(paths) },
    )
    .await;

    assert!(result.is_err());
    assert!(!tmp.path().join("Tasks.md").exists());
    assert!(!tmp.path().join("Tasks").exists());
}

#[tokio::test]
async fn collection_create_materializes_two_way_reverse_schema() {
    let tmp = TempDir::new().unwrap();
    svode_core::project::scaffold::scaffold(
        tmp.path(),
        "Test",
        "",
        "",
        svode_core::project::scaffold::Storage::Inherited,
    )
    .unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    std::fs::create_dir_all(tmp.path().join("Sprints")).unwrap();
    std::fs::write(
        tmp.path().join("Sprints/schema.yaml"),
        "columns: []\nviews: []\n",
    )
    .unwrap();
    let schema: CollectionSchema = serde_norway::from_str(
        "columns:\n  - name: Sprint\n    type: relation\n    relation: Sprints\n    two_way: Tasks\nviews: []\n",
    )
    .unwrap();
    let root = tmp.path().to_string_lossy().into_owned();
    let outcome = structural::create_collection(
        structural::CollectionCreate {
            space: root,
            parent_path: None,
            title: "Tasks".into(),
            body: None,
            icon: None,
            description: None,
            cover: None,
            schema,
            allocate_unique_title: false,
            project: None,
        },
        &IndexState::new().core,
        updates().core(),
        None,
        |paths| async move { Ok(paths) },
    )
    .await
    .unwrap();

    assert_eq!(outcome.schema.columns[0].two_way.as_deref(), Some("Tasks"));
    let reverse = engine::read_collection_schema(tmp.path().to_str().unwrap(), "Sprints").unwrap();
    assert_eq!(reverse.columns[0].name, "Tasks");
    assert_eq!(reverse.columns[0].relation.as_deref(), Some("Tasks"));
}

#[tokio::test]
async fn collection_create_rolls_back_after_reverse_schema_conflict() {
    let tmp = TempDir::new().unwrap();
    svode_core::project::scaffold::scaffold(
        tmp.path(),
        "Test",
        "",
        "",
        svode_core::project::scaffold::Storage::Inherited,
    )
    .unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    std::fs::create_dir_all(tmp.path().join("Sprints")).unwrap();
    let reverse_schema = "columns:\n  - { name: Tasks, type: text }\nviews: []\n";
    std::fs::write(tmp.path().join("Sprints/schema.yaml"), reverse_schema).unwrap();
    let schema: CollectionSchema = serde_norway::from_str(
        "columns:\n  - name: Sprint\n    type: relation\n    relation: Sprints\n    two_way: Tasks\nviews: []\n",
    )
    .unwrap();
    let root = tmp.path().to_string_lossy().into_owned();
    let result = structural::create_collection(
        structural::CollectionCreate {
            space: root,
            parent_path: None,
            title: "Tasks".into(),
            body: None,
            icon: None,
            description: None,
            cover: None,
            schema,
            allocate_unique_title: false,
            project: None,
        },
        &IndexState::new().core,
        updates().core(),
        None,
        |paths| async move { Ok(paths) },
    )
    .await;

    assert!(result.is_err());
    assert!(!tmp.path().join("Tasks.md").exists());
    assert!(!tmp.path().join("Tasks").exists());
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("Sprints/schema.yaml")).unwrap(),
        reverse_schema
    );
}

#[tokio::test]
async fn page_read_dates_without_registered_pool_preserve_all_native_roles() {
    let tmp = TempDir::new().unwrap();
    let state = IndexState::new();
    let space = tmp.path().to_str().unwrap();
    fs::create_dir_all(tmp.path().join("tasks")).unwrap();
    fs::create_dir_all(tmp.path().join("folder")).unwrap();
    fs::write(
        tmp.path().join("tasks/schema.yaml"),
        "columns: []\nviews: []\n",
    )
    .unwrap();
    for path in [
        "leaf.md",
        "folder/README.md",
        "tasks/item.md",
        "tasks/README.md",
        "README.md",
    ] {
        let source = "Body without frontmatter\n";
        fs::write(tmp.path().join(path), source).unwrap();
        let mut page = store::read(space, path).unwrap();
        let expected = serde_json::to_value(&page).unwrap();
        pages::apply_indexed_page_dates(&state.core, space, path, &mut page).await;
        assert_eq!(serde_json::to_value(page).unwrap(), expected);
        assert_eq!(fs::read_to_string(tmp.path().join(path)).unwrap(), source);
    }
    assert!(!tmp.path().join(".svode").exists());
    assert!(!tmp.path().join(".git").exists());
}

fn write_tree_config(tmp: &TempDir, exclude: Vec<&str>, include: Vec<&str>) {
    write_space_config(
        tmp.path(),
        &SpaceConfig {
            name: "Test".to_string(),
            description: String::new(),
            icon: "folder".to_string(),
            spaces: None,
            agent: None,
            defaults: None,
            git: None,
            assets: None,
            tree: Some(TreeSpaceConfig {
                exclude: exclude.into_iter().map(ToString::to_string).collect(),
                include: include.into_iter().map(ToString::to_string).collect(),
                show_ignored_placeholders: false,
                extensions: Default::default(),
            }),
            extensions: Default::default(),
        },
    )
    .expect("write config");
}

fn collect_markdown_rel_paths(tmp: &TempDir, root: &Path) -> Vec<String> {
    let policy = TreeIgnorePolicy::from_space_root(tmp.path());
    let mut rels = svode_core::content_tree::collect_markdown_paths(tmp.path(), root, &policy)
        .expect("collect markdown paths")
        .into_iter()
        .map(|path| {
            path.strip_prefix(tmp.path())
                .expect("relative path")
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect::<Vec<_>>();
    rels.sort();
    rels
}

async fn delete_for_test(tmp: &TempDir, path: &str) -> structural::DeleteOutcome {
    let index_state = IndexState::new();
    structural::delete(
        tmp.path().to_str().unwrap(),
        path,
        None,
        &index_state.core,
        updates().core(),
        None,
    )
    .await
    .expect("delete page")
}

async fn indexed_pool(state: &IndexState, space: &Path) -> SqlitePool {
    state
        .get_or_create(&IndexKey::Root(space.to_path_buf()))
        .await
        .expect("index pool")
}

async fn indexed_paths(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar::<_, String>("SELECT file_path FROM pages ORDER BY file_path")
        .fetch_all(pool)
        .await
        .expect("indexed paths")
}

#[test]
fn targeted_markdown_collection_uses_tree_ignore_policy() {
    let tmp = TempDir::new().unwrap();
    write_tree_config(&tmp, vec!["node_modules"], vec![]);
    std::fs::create_dir_all(tmp.path().join("docs").join(".cache")).unwrap();
    std::fs::create_dir_all(tmp.path().join("node_modules").join("pkg")).unwrap();
    std::fs::write(tmp.path().join("docs").join("keep.md"), "keep").unwrap();
    std::fs::write(tmp.path().join("docs").join(".notes.md"), "notes").unwrap();
    std::fs::write(
        tmp.path().join("docs").join(".cache").join("hidden.md"),
        "hidden",
    )
    .unwrap();
    std::fs::write(
        tmp.path()
            .join("node_modules")
            .join("pkg")
            .join("README.md"),
        "ignored",
    )
    .unwrap();

    assert_eq!(
        collect_markdown_rel_paths(&tmp, &tmp.path().join("docs")),
        vec!["docs/.notes.md".to_string(), "docs/keep.md".to_string()]
    );
    assert!(collect_markdown_rel_paths(&tmp, &tmp.path().join("node_modules")).is_empty());
}

#[tokio::test]
async fn shared_delete_page_deletes_document_and_reports_changed_paths() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("Note.md"), "note").unwrap();

    let result = delete_for_test(&tmp, "Note.md").await;

    assert!(!tmp.path().join("Note.md").exists());
    assert_eq!(result.deleted_root, "Note.md");
    assert_eq!(result.deleted_paths, vec!["Note.md".to_string()]);
    assert!(result.changed_paths.contains(&"Note.md".to_string()));
}

#[tokio::test]
async fn shared_delete_page_removes_targeted_index_rows_and_fts() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    let state = IndexState::new();
    write_tree_config(&tmp, vec![], vec![]);
    std::fs::write(space.join("Note.md"), "search-token body").unwrap();
    index::update::update_page(&state, space, &space.join("Note.md"))
        .await
        .unwrap();
    let pool = indexed_pool(&state, space).await;

    let result = structural::delete(
        space.to_str().unwrap(),
        "Note.md",
        Some(space.to_str().unwrap()),
        &state.core,
        updates().core(),
        None,
    )
    .await
    .expect("delete page");

    assert_eq!(result.deleted_paths, vec!["Note.md".to_string()]);
    assert!(indexed_paths(&pool).await.is_empty());
    let hits = svode_core::index::search::search_fts(&pool, "search-token", None, None, 10)
        .await
        .unwrap();
    assert!(hits.is_empty());
}

#[tokio::test]
async fn shared_delete_page_deletes_collection_item_without_schema() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("Tasks")).unwrap();
    std::fs::write(
        tmp.path().join("Tasks").join("schema.yaml"),
        "columns: []\n",
    )
    .unwrap();
    std::fs::write(tmp.path().join("Tasks").join("Item.md"), "item").unwrap();

    let result = delete_for_test(&tmp, "Tasks/Item.md").await;

    assert!(!tmp.path().join("Tasks").join("Item.md").exists());
    assert!(tmp.path().join("Tasks").join("schema.yaml").exists());
    assert_eq!(result.deleted_root, "Tasks/Item.md");
    assert_eq!(result.deleted_paths, vec!["Tasks/Item.md".to_string()]);
    assert!(result.changed_paths.contains(&"Tasks/Item.md".to_string()));
}

#[tokio::test]
async fn shared_delete_page_deletes_folder_document_from_readme_path() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("Folder")).unwrap();
    std::fs::write(tmp.path().join("Folder").join("README.md"), "folder").unwrap();
    std::fs::write(tmp.path().join("Folder").join("Child.md"), "child").unwrap();

    let result = delete_for_test(&tmp, "Folder/README.md").await;

    assert!(!tmp.path().join("Folder").exists());
    assert_eq!(result.deleted_root, "Folder");
    assert!(
        result
            .deleted_paths
            .contains(&"Folder/README.md".to_string())
    );
    assert!(
        result
            .deleted_paths
            .contains(&"Folder/Child.md".to_string())
    );
    assert!(
        result
            .changed_paths
            .contains(&"Folder/README.md".to_string())
    );
    assert!(
        result
            .changed_paths
            .contains(&"Folder/Child.md".to_string())
    );
}

#[tokio::test]
async fn targeted_convert_to_folder_replaces_stale_leaf_index_row() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    let state = IndexState::new();
    std::fs::write(space.join("Topic.md"), "leaf-body-token").unwrap();
    index::update::update_page(&state, space, &space.join("Topic.md"))
        .await
        .unwrap();
    let pool = indexed_pool(&state, space).await;

    let page = store::convert_page_to_folder(space, "Topic.md", None).unwrap();
    svode_core::index::update::publish_paths_or_repair(
        &state.core,
        updates().core(),
        svode_core::git::state::detected_cli().as_ref(),
        Some(space.to_str().unwrap()),
        space.to_str().unwrap(),
        ["Topic.md".to_string()]
            .iter()
            .chain(std::slice::from_ref(&page.path))
            .map(|path| space.join(path))
            .collect(),
        "convert_page_to_folder",
    )
    .await;

    assert_eq!(page.path, "Topic/README.md");
    assert_eq!(
        indexed_paths(&pool).await,
        vec!["Topic/README.md".to_string()]
    );
    assert!(
        svode_core::index::search::search_fts(&pool, "leaf-body-token", None, None, 10)
            .await
            .unwrap()
            .iter()
            .all(|row| row.path != "Topic.md")
    );
}

#[tokio::test]
async fn targeted_convert_to_leaf_replaces_stale_readme_index_row() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    let state = IndexState::new();
    std::fs::create_dir_all(space.join("Topic")).unwrap();
    std::fs::write(space.join("Topic").join("README.md"), "readme-body-token").unwrap();
    index::update::update_page(&state, space, &space.join("Topic").join("README.md"))
        .await
        .unwrap();
    let pool = indexed_pool(&state, space).await;

    let (page, _) = store::convert_page_to_leaf(space, "Topic/README.md", None).unwrap();
    svode_core::index::update::publish_paths_or_repair(
        &state.core,
        updates().core(),
        svode_core::git::state::detected_cli().as_ref(),
        Some(space.to_str().unwrap()),
        space.to_str().unwrap(),
        ["Topic/README.md".to_string()]
            .iter()
            .chain(std::slice::from_ref(&page.path))
            .map(|path| space.join(path))
            .collect(),
        "convert_page_to_leaf",
    )
    .await;

    assert_eq!(page.path, "Topic.md");
    assert_eq!(indexed_paths(&pool).await, vec!["Topic.md".to_string()]);
    assert!(
        svode_core::index::search::search_fts(&pool, "readme-body-token", None, None, 10)
            .await
            .unwrap()
            .iter()
            .all(|row| row.path != "Topic/README.md")
    );
}

#[tokio::test]
async fn targeted_duplicate_indexes_created_tree_only() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    let state = IndexState::new();
    std::fs::write(
        space.join("Original.md"),
        "---\ntitle: Original\n---\noriginal-token",
    )
    .unwrap();
    index::update::update_page(&state, space, &space.join("Original.md"))
        .await
        .unwrap();
    let pool = indexed_pool(&state, space).await;

    let page = structural::duplicate(
        space.to_str().unwrap(),
        "Original.md",
        Some(space.to_str().unwrap()),
        &state.core,
        updates().core(),
        None,
    )
    .await
    .unwrap();

    assert_eq!(page.path, "Original (copy).md");
    assert_eq!(
        indexed_paths(&pool).await,
        vec!["Original (copy).md".to_string(), "Original.md".to_string()]
    );
    let hits = svode_core::index::search::search_fts(&pool, "original-token", None, None, 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 2);
}

#[tokio::test]
async fn title_update_renames_collection_tree_and_rebases_indexes_and_backlinks() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    write_tree_config(&tmp, vec![], vec![]);
    std::fs::create_dir_all(space.join(".git")).unwrap();
    std::fs::create_dir_all(space.join("Old collection")).unwrap();
    std::fs::write(
        space.join("Old collection").join("schema.yaml"),
        "columns: []\n",
    )
    .unwrap();
    std::fs::write(
        space.join("Old collection").join("README.md"),
        "---\ntitle: Old collection\n---\ncollection-body-token\n",
    )
    .unwrap();
    std::fs::write(
        space.join("Old collection").join("Item.md"),
        "---\ntitle: Item\n---\nitem-body-token\n",
    )
    .unwrap();
    std::fs::write(
        space.join("Source.md"),
        "---\ntitle: Source\n---\nSee [Old collection](<Old collection/README.md>) and [Item](<Old collection/Item.md>).\n",
    )
    .unwrap();

    let index_state = IndexState::new();
    let pool = indexed_pool(&index_state, space).await;
    index::reindex::full_reindex(&pool, space, &[])
        .await
        .unwrap();
    let nonces = WriteNonceRegistry::new();

    let updated = update_title(
        space,
        "Old collection/README.md",
        "Renamed collection",
        Some(space),
        &index_state,
        &nonces,
    )
    .await
    .expect("update collection title");

    assert_eq!(updated.path, "Renamed collection/README.md");
    assert!(!space.join("Old collection").exists());
    assert!(space.join("Renamed collection").join("README.md").is_file());
    assert!(space.join("Renamed collection").join("Item.md").is_file());
    assert_eq!(
        std::fs::read_to_string(space.join("Source.md")).unwrap(),
        "---\ntitle: Source\n---\nSee [Renamed collection](<Renamed collection/README.md>) and [Item](<Renamed collection/Item.md>).\n"
    );
    assert_eq!(
        indexed_paths(&pool).await,
        vec![
            "Renamed collection/Item.md".to_string(),
            "Renamed collection/README.md".to_string(),
            "Source.md".to_string(),
        ]
    );
    let item_flags: (Option<String>, i64, i64) = sqlx::query_as(
        "SELECT collection_root_path, in_collection, is_item_head FROM pages WHERE file_path = ?",
    )
    .bind("Renamed collection/Item.md")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(item_flags, (Some("Renamed collection".to_string()), 1, 1));
    let source_manifest_paths = sqlx::query_scalar::<_, String>(
        "SELECT source_path FROM knowledge_source_manifest ORDER BY source_kind, source_path",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        source_manifest_paths,
        vec![
            "Renamed collection/schema.yaml".to_string(),
            "Renamed collection/Item.md".to_string(),
            "Renamed collection/README.md".to_string(),
            "Source.md".to_string(),
        ]
    );
    let knowledge_paths = sqlx::query_scalar::<_, String>(
        "SELECT source_path FROM knowledge_documents ORDER BY source_path",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        knowledge_paths,
        vec![
            "Renamed collection".to_string(),
            "Renamed collection/Item.md".to_string(),
            "Source.md".to_string(),
        ]
    );
    let target_urls = sqlx::query_scalar::<_, String>(
        "SELECT target_url FROM knowledge_links WHERE source_path = 'Source.md' ORDER BY target_url",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        target_urls,
        vec![
            "Renamed collection/Item.md".to_string(),
            "Renamed collection/README.md".to_string(),
        ]
    );
    let backlinks = index_state
        .backlinks_for(&IndexKey::Root(space.to_path_buf()))
        .await;
    assert!(
        backlinks
            .get_backlinks("Old collection/README.md")
            .is_empty()
    );
    assert!(backlinks.get_backlinks("Old collection/Item.md").is_empty());
    for path in ["Renamed collection/README.md", "Renamed collection/Item.md"] {
        let incoming = backlinks.get_backlinks(path);
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].source_path, "Source.md");
        assert_eq!(incoming[0].link_count, 1);
    }
}

#[tokio::test]
async fn title_update_ignores_unrelated_broken_schemas_for_standalone_pages() {
    for project_aware in [false, true] {
        for folder in [false, true] {
            for broken_yaml in ["columns:\n  - { name: Active }\n", "columns: ["] {
                let tmp = TempDir::new().unwrap();
                let root = tmp.path();
                write_tree_config(&tmp, vec![], vec![]);
                std::fs::create_dir_all(root.join(".git")).unwrap();
                std::fs::create_dir_all(root.join("Broken collection")).unwrap();
                let schema_path = root.join("Broken collection/schema.yaml");
                std::fs::write(&schema_path, broken_yaml).unwrap();
                std::fs::write(root.join("Broken collection/item.md"), "untouched").unwrap();
                let path = if folder {
                    "utp/partnerships/README.md"
                } else {
                    "utp/partnerships.md"
                };
                let expected = if folder {
                    "utp/Партнёрства/README.md"
                } else {
                    "utp/Партнёрства.md"
                };
                std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
                std::fs::write(
                    root.join(path),
                    "---\nid: stable-id\ntitle: Partnerships\nicon: book\n---\nBody\n",
                )
                .unwrap();
                if folder {
                    std::fs::write(root.join("utp/partnerships/child.md"), "Child").unwrap();
                    std::fs::write(
                        root.join("Source.md"),
                        "[head](utp/partnerships/README.md) [child](utp/partnerships/child.md)",
                    )
                    .unwrap();
                }
                let index_state = IndexState::new();
                if folder {
                    let backlinks = index_state
                        .backlinks_for(&IndexKey::Root(root.to_path_buf()))
                        .await;
                    backlinks.update_file(root, "Source.md").unwrap();
                }
                let nonces = WriteNonceRegistry::new();
                let before = store::read(root.to_str().unwrap(), path).unwrap();
                let updated = update_title(
                    root,
                    path,
                    "Партнёрства",
                    project_aware.then_some(root),
                    &index_state,
                    &nonces,
                )
                .await
                .unwrap();
                assert_eq!(updated.meta.title, "Партнёрства");
                assert_eq!(updated.meta.extra.get("id"), before.meta.extra.get("id"));
                assert_eq!(updated.meta.icon, before.meta.icon);
                assert_eq!(updated.body, before.body);
                assert_eq!(updated.path, expected);
                assert!(updated.warnings.is_empty());
                assert!(!root.join(path).exists());
                assert_eq!(std::fs::read_to_string(&schema_path).unwrap(), broken_yaml);
                assert_eq!(
                    std::fs::read_to_string(root.join("Broken collection/item.md")).unwrap(),
                    "untouched"
                );
                if folder {
                    assert_eq!(
                        std::fs::read_to_string(root.join("utp/Партнёрства/child.md")).unwrap(),
                        "Child"
                    );
                    let source = std::fs::read_to_string(root.join("Source.md")).unwrap();
                    assert!(source.contains("utp/Партнёрства/README.md"), "{source}");
                    assert!(source.contains("utp/Партнёрства/child.md"), "{source}");
                }
            }
        }
    }
}

#[tokio::test]
async fn title_update_defers_relation_domain_rename_and_retries_the_same_title() {
    for (path, capability, expected) in [
        ("Page.md", "schema.yaml", "Renamed Page.md"),
        (
            "Tasks/Page.md",
            "Tasks/schema.yaml",
            "Tasks/Renamed Page.md",
        ),
        (
            "Tasks/README.md",
            "Tasks/schema.yaml",
            "Renamed Page/README.md",
        ),
        (
            "Folder/README.md",
            "Folder/Nested/schema.yaml",
            "Renamed Page/README.md",
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("Broken collection")).unwrap();
        let broken = root.join("Broken collection/schema.yaml");
        std::fs::write(&broken, "columns:\n  - { name: Active }\n").unwrap();
        std::fs::create_dir_all(root.join(capability).parent().unwrap()).unwrap();
        std::fs::write(root.join(capability), "columns: []\n").unwrap();
        std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        std::fs::write(
            root.join(path),
            "---\nid: stable-id\ntitle: Page\n---\nBody\n",
        )
        .unwrap();
        std::fs::write(root.join("Source.md"), format!("[Page]({path})")).unwrap();
        let index_state = IndexState::new();
        let nonces = WriteNonceRegistry::new();
        let updated = update_title(root, path, "Renamed Page", None, &index_state, &nonces)
            .await
            .unwrap();
        assert_eq!(updated.meta.title, "Renamed Page");
        assert_eq!(updated.path, path);
        assert!(!root.join(expected).exists());
        assert_eq!(
            std::fs::read_to_string(root.join("Source.md")).unwrap(),
            format!("[Page]({path})")
        );
        let warning = updated
            .warnings
            .iter()
            .find(|w| w.kind == "filename_rename_deferred")
            .unwrap();
        assert_eq!(warning.path.as_deref(), Some(path));
        assert!(warning.message.contains(broken.to_str().unwrap()));
        assert!(warning.message.contains("missing field `type`"));
        std::fs::write(&broken, "columns: []\n").unwrap();
        let retried = update_title(root, path, "Renamed Page", None, &index_state, &nonces)
            .await
            .unwrap();
        assert_eq!(retried.path, expected);
        assert_eq!(retried.meta.extra.get("id"), updated.meta.extra.get("id"));
        assert_eq!(retried.body, updated.body);
        assert!(retried.warnings.is_empty());
        assert!(!root.join(path).exists());
    }
}

#[tokio::test]
async fn targeted_nested_collection_convert_recomputes_descendant_flags() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    let state = IndexState::new();
    std::fs::create_dir_all(space.join("Tasks")).unwrap();
    std::fs::write(space.join("Tasks").join("README.md"), "Tasks").unwrap();
    std::fs::write(space.join("Tasks").join("Item.md"), "item-token").unwrap();
    index::update::update_page(&state, space, &space.join("Tasks").join("Item.md"))
        .await
        .unwrap();
    let pool = indexed_pool(&state, space).await;

    let collection_path =
        store::convert_page_to_nested_collection(space, "Tasks/README.md").unwrap();
    svode_core::index::update::publish_tree_or_repair(
        &state.core,
        updates().core(),
        svode_core::git::state::detected_cli().as_ref(),
        Some(space.to_str().unwrap()),
        space.to_str().unwrap(),
        &collection_path,
        "convert_page_to_nested_collection",
    )
    .await;

    let flags: (Option<String>, i64, i64) = sqlx::query_as(
        "SELECT collection_root_path, in_collection, is_item_head FROM pages WHERE file_path = ?",
    )
    .bind("Tasks/Item.md")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(flags, (Some("Tasks".to_string()), 1, 1));
}

#[tokio::test]
async fn shared_convert_to_collection_preserves_leaf_and_refreshes_index_tree() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    let state = IndexState::new();
    std::fs::write(
        space.join("Topic.md"),
        "---\ntitle: Topic\nstatus: draft\n---\nleaf-body-token",
    )
    .unwrap();
    std::fs::write(space.join("Reference.md"), "[Topic](Topic.md)").unwrap();
    index::update::update_page(&state, space, &space.join("Topic.md"))
        .await
        .unwrap();
    index::update::update_page(&state, space, &space.join("Reference.md"))
        .await
        .unwrap();
    let pool = indexed_pool(&state, space).await;

    let result = structural::convert_to_collection(
        space.to_str().unwrap(),
        "Topic.md",
        Some(space.to_str().unwrap()),
        &state.core,
        updates().core(),
        None,
    )
    .await
    .expect("convert leaf to collection");

    assert_eq!(result.old_path, "Topic.md");
    assert_eq!(result.collection_path, "Topic");
    assert_eq!(result.readme_path, "Topic/README.md");
    assert_eq!(result.schema_path, "Topic/schema.yaml");
    assert_eq!(result.page.body, "leaf-body-token");
    assert_eq!(
        result
            .page
            .meta
            .extra
            .get("status")
            .and_then(|value| value.as_str()),
        Some("draft")
    );
    assert!(space.join("Topic").join("schema.yaml").exists());
    assert!(!space.join("Topic.md").exists());
    assert_eq!(
        std::fs::read_to_string(space.join("Reference.md")).unwrap(),
        "[Topic](Topic/README.md)"
    );
    assert_eq!(
        indexed_paths(&pool).await,
        vec!["Reference.md".to_string(), "Topic/README.md".to_string()]
    );
    assert!(
        svode_core::index::search::search_fts(&pool, "leaf-body-token", None, None, 10)
            .await
            .unwrap()
            .iter()
            .any(|row| row.path == "Topic/README.md")
    );
}

#[tokio::test]
async fn shared_convert_to_collection_supports_folder_document_and_bare_folder() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    let state = IndexState::new();
    std::fs::create_dir_all(space.join("Folder")).unwrap();
    std::fs::write(
        space.join("Folder").join("README.md"),
        "folder-document-token",
    )
    .unwrap();
    std::fs::create_dir_all(space.join("Bare")).unwrap();

    let folder_result = structural::convert_to_collection(
        space.to_str().unwrap(),
        "Folder/README.md",
        Some(space.to_str().unwrap()),
        &state.core,
        updates().core(),
        None,
    )
    .await
    .expect("convert folder document");
    let bare_result = structural::convert_to_collection(
        space.to_str().unwrap(),
        "Bare",
        Some(space.to_str().unwrap()),
        &state.core,
        updates().core(),
        None,
    )
    .await
    .expect("convert bare folder");

    assert_eq!(folder_result.collection_path, "Folder");
    assert_eq!(folder_result.readme_path, "Folder/README.md");
    assert_eq!(folder_result.page.body, "folder-document-token");
    assert!(space.join("Folder").join("schema.yaml").exists());
    assert_eq!(bare_result.collection_path, "Bare");
    assert_eq!(bare_result.readme_path, "Bare/README.md");
    assert!(space.join("Bare").join("schema.yaml").exists());
}

#[tokio::test]
async fn shared_convert_to_collection_rejects_existing_collection_readme() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    let state = IndexState::new();
    std::fs::create_dir_all(space.join("Tasks")).unwrap();
    std::fs::write(space.join("Tasks").join("README.md"), "tasks").unwrap();
    std::fs::write(space.join("Tasks").join("schema.yaml"), "columns: []\n").unwrap();

    let result = structural::convert_to_collection(
        space.to_str().unwrap(),
        "Tasks/README.md",
        Some(space.to_str().unwrap()),
        &state.core,
        updates().core(),
        None,
    )
    .await;

    assert!(
        matches!(result, Err(AppError::General(message)) if message.contains("already a collection"))
    );
}

#[tokio::test]
async fn shared_convert_to_collection_preserves_leaf_when_target_folder_exists() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    let state = IndexState::new();
    std::fs::write(space.join("Topic.md"), "topic-body").unwrap();
    std::fs::create_dir(space.join("Topic")).unwrap();

    let result = structural::convert_to_collection(
        space.to_str().unwrap(),
        "Topic.md",
        Some(space.to_str().unwrap()),
        &state.core,
        updates().core(),
        None,
    )
    .await;

    assert!(matches!(result, Err(AppError::FileAlreadyExists(path)) if path == "Topic"));
    assert_eq!(
        std::fs::read_to_string(space.join("Topic.md")).unwrap(),
        "topic-body"
    );
    assert!(!space.join("Topic").join("schema.yaml").exists());
}

#[tokio::test]
async fn shared_delete_page_returns_error_for_missing_path() {
    let tmp = TempDir::new().unwrap();
    let index_state = IndexState::new();

    let result = structural::delete(
        tmp.path().to_str().unwrap(),
        "Missing.md",
        None,
        &index_state.core,
        updates().core(),
        None,
    )
    .await;

    assert!(matches!(result, Err(AppError::FileNotFound(path)) if path == "Missing.md"));
}

#[test]
fn shared_reorder_pages_handles_semantic_paths_and_preserves_other_keys() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    std::fs::write(space.join("note.md"), "note").unwrap();
    std::fs::create_dir(space.join("folder")).unwrap();
    std::fs::write(space.join("folder/README.md"), "folder").unwrap();
    std::fs::write(space.join("folder/a.md"), "a").unwrap();
    std::fs::write(space.join("folder/b.md"), "b").unwrap();
    std::fs::create_dir(space.join("collection")).unwrap();
    std::fs::write(space.join("collection/README.md"), "collection").unwrap();
    std::fs::write(
        space.join("collection/schema.yaml"),
        "columns: []\nviews: []\n",
    )
    .unwrap();
    let mut order = std::collections::BTreeMap::new();
    order.insert(
        ".".to_string(),
        vec![
            "note.md".to_string(),
            "folder".to_string(),
            "collection".to_string(),
        ],
    );
    order.insert(
        "folder".to_string(),
        vec!["a.md".to_string(), "b.md".to_string()],
    );
    svode_core::content_tree::replace_order_sections(space, order).unwrap();

    let result = reorder_content(
        space.to_str().unwrap(),
        "",
        vec![
            "collection/README.md".to_string(),
            "folder/README.md".to_string(),
            "note.md".to_string(),
        ],
    )
    .unwrap();

    assert_eq!(result.parent_path, "");
    assert_eq!(
        result.previous_order,
        vec![
            "note.md".to_string(),
            "folder/README.md".to_string(),
            "collection/README.md".to_string(),
        ]
    );
    let saved = svode_core::content_tree::read_order(space);
    assert_eq!(
        saved.get(".").unwrap(),
        &vec![
            "collection".to_string(),
            "folder".to_string(),
            "note.md".to_string(),
        ]
    );
    assert_eq!(
        saved.get("folder").unwrap(),
        &vec!["a.md".to_string(), "b.md".to_string()]
    );

    let nested = reorder_content(
        space.to_str().unwrap(),
        "folder/README.md",
        vec!["folder/b.md".to_string(), "folder/a.md".to_string()],
    )
    .unwrap();
    assert_eq!(nested.parent_path, "folder");
    assert_eq!(
        svode_core::content_tree::read_order(space)
            .get("folder")
            .unwrap(),
        &vec!["b.md".to_string(), "a.md".to_string()]
    );
}

#[test]
fn shared_reorder_pages_rejects_invalid_permutation_without_writing() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    std::fs::write(space.join("a.md"), "a").unwrap();
    std::fs::write(space.join("b.md"), "b").unwrap();
    let mut order = std::collections::BTreeMap::new();
    order.insert(
        ".".to_string(),
        vec!["a.md".to_string(), "b.md".to_string()],
    );
    svode_core::content_tree::replace_order_sections(space, order).unwrap();
    let before = std::fs::read(space.join(".svode/order.json")).unwrap();

    for invalid in [
        vec!["a.md".to_string(), "a.md".to_string()],
        vec!["a.md".to_string()],
        vec!["a.md".to_string(), "foreign.md".to_string()],
    ] {
        let result = reorder_content(space.to_str().unwrap(), "", invalid);
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(space.join(".svode/order.json")).unwrap(),
            before
        );
    }
}

#[test]
fn tree_order_save_refuses_an_unreadable_order_file() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    std::fs::write(space.join("a.md"), "a").unwrap();
    std::fs::create_dir_all(space.join(".svode")).unwrap();
    let order_path = space.join(".svode/order.json");
    let conflicted = "{\n<<<<<<< HEAD\n  \".\": [\"a.md\"]\n=======\n>>>>>>> theirs\n}\n";
    std::fs::write(&order_path, conflicted).unwrap();

    let order = std::collections::BTreeMap::from([(".".to_string(), vec!["a.md".to_string()])]);
    let error =
        AppError::from(svode_core::content_tree::replace_order_sections(space, order).unwrap_err());

    let value = serde_json::to_value(&error).unwrap();
    assert_eq!(value["kind"], "tree_order_unreadable");
    assert_eq!(value["path"], order_path.display().to_string());
    assert_eq!(std::fs::read_to_string(&order_path).unwrap(), conflicted);
}

#[test]
fn tree_order_save_keeps_the_place_of_file_sections() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    std::fs::create_dir_all(space.join(".svode")).unwrap();
    let order_path = space.join(".svode/order.json");
    let written = "{\n  \"2024\": [\n    \"b.md\"\n  ],\n  \".\": [\n    \"2024\",\n    \"a\"\n  ],\n  \"a\": [\n    \"a1.md\",\n    \"a2.md\"\n  ]\n}";
    std::fs::write(&order_path, written).unwrap();
    let order = |a: &[&str]| {
        std::collections::BTreeMap::from([
            (".".to_string(), vec!["2024".to_string(), "a".to_string()]),
            (
                "a".to_string(),
                a.iter().map(|name| name.to_string()).collect(),
            ),
            ("2024".to_string(), vec!["b.md".to_string()]),
        ])
    };

    let unchanged =
        svode_core::content_tree::replace_order_sections(space, order(&["a1.md", "a2.md"]));
    assert!(!unchanged.unwrap());
    assert_eq!(std::fs::read_to_string(&order_path).unwrap(), written);

    let changed =
        svode_core::content_tree::replace_order_sections(space, order(&["a2.md", "a1.md"]));
    assert!(changed.unwrap());
    assert_eq!(
        std::fs::read_to_string(&order_path).unwrap(),
        written.replace("\"a1.md\",\n    \"a2.md\"", "\"a2.md\",\n    \"a1.md\"")
    );
}

#[tokio::test]
async fn tree_order_save_of_one_section_keeps_the_others_and_versions_only_a_change() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    std::fs::create_dir(space.join(".git")).unwrap();
    std::fs::create_dir_all(space.join(".svode")).unwrap();
    let order_path = space.join(".svode/order.json");
    let written = "{\n  \".\": [\n    \"ideas\",\n    \"notes\"\n  ],\n  \"ideas\": [\n    \"z.md\",\n    \"a.md\"\n  ],\n  \"notes\": [\n    \"n2.md\",\n    \"n1.md\"\n  ]\n}";
    std::fs::write(&order_path, written).unwrap();
    let runtime = Arc::new(svode_core::git::state::GitRuntime::new());
    let autocommit = AutocommitService::new(runtime.clone(), Arc::new(QuietHost));
    let space_str = space.to_str().unwrap();
    let root = |names: &[&str]| {
        BTreeMap::from([(
            ".".to_string(),
            names.iter().map(|name| name.to_string()).collect(),
        )])
    };

    pages::save_order_sections(
        space_str,
        root(&["ideas", "notes"]),
        Some(space_str),
        &autocommit,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&order_path).unwrap(), written);
    assert!(runtime.pending().peek_under(space).is_empty());

    pages::save_order_sections(
        space_str,
        root(&["notes", "ideas"]),
        Some(space_str),
        &autocommit,
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&order_path).unwrap(),
        written.replace(
            "\"ideas\",\n    \"notes\"\n  ],\n  \"ideas\"",
            "\"notes\",\n    \"ideas\"\n  ],\n  \"ideas\""
        )
    );
    let pending = runtime.pending().peek_under(space);
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].change.as_ref().map(|change| change.op.clone()),
        Some(StructuralOp::Reorder)
    );
    assert_eq!(pending[0].paths, vec![order_path.clone()]);
}

#[tokio::test]
async fn shared_rename_rejects_parent_change_and_preserves_sibling_position() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    for folder in ["target", "a", "b"] {
        std::fs::create_dir(space.join(folder)).unwrap();
    }
    let mut order = std::collections::BTreeMap::new();
    order.insert(".".to_string(), vec!["a".to_string(), "b".to_string()]);
    svode_core::content_tree::replace_order_sections(space, order).unwrap();
    let index_state = IndexState::new();

    let invalid = structural::rename(
        space.to_str().unwrap(),
        "a",
        "target/a",
        None,
        &index_state.core,
        updates().core(),
        None,
    )
    .await;
    assert!(invalid.is_err());
    assert!(space.join("a").is_dir());

    structural::rename(
        space.to_str().unwrap(),
        "a",
        "renamed",
        None,
        &index_state.core,
        updates().core(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        svode_core::content_tree::read_order(space)
            .get(".")
            .unwrap(),
        &vec!["renamed".to_string(), "b".to_string()]
    );
}

#[tokio::test]
async fn a_leaf_turned_into_a_folder_page_keeps_its_place_among_its_siblings() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    for name in ["A", "X", "B", "Y"] {
        std::fs::write(
            space.join(format!("{name}.md")),
            format!("---\ntitle: {name}\n---\n"),
        )
        .unwrap();
    }
    let mut order = std::collections::BTreeMap::new();
    order.insert(
        ".".to_string(),
        ["A.md", "X.md", "B.md", "Y.md"].map(String::from).to_vec(),
    );
    svode_core::content_tree::replace_order_sections(space, order).unwrap();
    let space = space.to_str().unwrap();

    let converted = structural::convert_to_folder(
        space,
        "X.md",
        None,
        &IndexState::new().core,
        updates().core(),
        None,
    )
    .await
    .unwrap();

    assert_eq!(converted.page.path, "X/README.md");
    assert_eq!(
        svode_core::content_tree::read_order(tmp.path())
            .get(".")
            .unwrap(),
        &["A.md", "X", "B.md", "Y.md"].map(String::from).to_vec()
    );
    let rows = crate::files::tree::list_tree_children_checked(space, None)
        .unwrap()
        .into_iter()
        .map(|node| node.path)
        .collect::<Vec<_>>();
    assert_eq!(rows, ["A.md", "X/README.md", "B.md", "Y.md"]);
}

#[tokio::test]
async fn shared_move_folder_and_leaf_conversion_use_the_structural_owner() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path().to_str().unwrap();
    std::fs::create_dir(tmp.path().join("target")).unwrap();
    std::fs::write(tmp.path().join("Page.md"), "---\ntitle: Page\n---\nbody").unwrap();
    let state = IndexState::new();

    let moved = structural::move_page(
        space,
        "Page.md",
        "target",
        None,
        &state.core,
        updates().core(),
        None,
    )
    .await
    .unwrap()
    .new_path;
    assert_eq!(moved, "target/Page.md");

    let nested =
        structural::convert_to_folder(space, &moved, None, &state.core, updates().core(), None)
            .await
            .unwrap()
            .page
            .path;
    assert_eq!(nested, "target/Page/README.md");

    let leaf =
        structural::convert_to_leaf(space, &nested, None, &state.core, updates().core(), None)
            .await
            .unwrap()
            .page
            .path;
    assert_eq!(leaf, "target/Page.md");
    assert!(tmp.path().join(&leaf).is_file());
}

#[tokio::test]
async fn title_update_isolates_other_spaces_and_preserves_scoped_relation_rewrites() {
    for with_relation in [false, true] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let child = root.join("spaces/design");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("Tasks")).unwrap();
        std::fs::create_dir_all(child.join("Decisions")).unwrap();
        write_space_config(
            root,
            &SpaceConfig {
                name: "Root".into(),
                description: String::new(),
                icon: "folder".into(),
                spaces: Some(vec![crate::space::types::SpaceRef {
                    id: "design".into(),
                    path: "spaces/design".into(),
                    repo: None,
                    extensions: Default::default(),
                }]),
                agent: None,
                defaults: None,
                git: None,
                assets: None,
                tree: None,
                extensions: Default::default(),
            },
        )
        .unwrap();
        let child_schema = child.join("Decisions/schema.yaml");
        let schema = if with_relation {
            "columns:\n  - name: Task\n    type: relation\n    relation: Tasks\n    relation_scope: root\n"
        } else {
            "columns:\n  - { name: Active }\n"
        };
        std::fs::write(&child_schema, schema).unwrap();
        if with_relation {
            std::fs::write(root.join("Tasks/schema.yaml"), "columns: []\n").unwrap();
        }
        std::fs::write(root.join("Tasks/Page.md"), "---\ntitle: Page\n---\nBody\n").unwrap();
        std::fs::write(
            child.join("Decisions/Decision.md"),
            "---\ntitle: Decision\nTask: [Page.md]\n---\nBody\n",
        )
        .unwrap();
        let index_state = IndexState::new();
        let updated = update_title(
            root,
            "Tasks/Page.md",
            "Новое имя",
            Some(root),
            &index_state,
            &WriteNonceRegistry::new(),
        )
        .await
        .unwrap();
        assert_eq!(updated.path, "Tasks/Новое имя.md");
        assert!(updated.warnings.is_empty());
        assert_eq!(std::fs::read_to_string(&child_schema).unwrap(), schema);
        let page = store::read(child.to_str().unwrap(), "Decisions/Decision.md").unwrap();
        let expected = if with_relation {
            "Новое имя.md"
        } else {
            "Page.md"
        };
        assert_eq!(
            page.meta.extra["Task"].as_sequence().unwrap()[0].as_str(),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn write_page_keeps_the_path_of_a_page_with_a_deferred_filename() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    write_tree_config(&tmp, vec![], vec![]);
    std::fs::create_dir_all(space.join(".git")).unwrap();
    std::fs::write(
        space.join("Old name.md"),
        "---\ntitle: Old name\n---\nBody\n",
    )
    .unwrap();
    // The title is saved while its filename cannot follow: the name is taken.
    std::fs::write(space.join("New name.md"), "---\ntitle: Taken\n---\n").unwrap();
    let space_str = space.to_string_lossy().into_owned();
    let (index_state, nonces) = (IndexState::new(), WriteNonceRegistry::new());
    let renamed = update_title(
        space,
        "Old name.md",
        "New name",
        None,
        &index_state,
        &nonces,
    )
    .await
    .unwrap();
    assert_eq!(renamed.path, "Old name.md");
    assert_eq!(renamed.meta.title, "New name");
    std::fs::remove_file(space.join("New name.md")).unwrap();

    let version = store::read(&space_str, "Old name.md")
        .unwrap()
        .source_version
        .unwrap()
        .as_str()
        .to_string();
    let saved = write_page_body_shared(
        space_str.clone(),
        "Old name.md".into(),
        "Edited\n".into(),
        None,
        Some(version),
        &index_state.core,
        updates().core(),
        &nonces,
        None,
        |mut paths| async {
            paths.push(PathBuf::from(space));
            Ok(paths)
        },
    )
    .await
    .unwrap();

    assert_eq!(saved.new_path, None);
    assert!(saved.warnings.is_empty());
    assert!(!space.join("New name.md").exists());
    let page = store::read(&space_str, "Old name.md").unwrap();
    assert_eq!(page.meta.title, "New name");
    assert_eq!(page.body, "Edited\n");
}

#[tokio::test]
async fn write_page_passes_the_source_version_and_returns_the_version_of_its_result() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    write_tree_config(&tmp, vec![], vec![]);
    std::fs::create_dir_all(space.join(".git")).unwrap();
    std::fs::write(space.join("Page.md"), "---\ntitle: Page\n---\nLoaded\n").unwrap();
    let space_str = space.to_string_lossy().into_owned();
    let loaded = store::read(&space_str, "Page.md").unwrap();
    let loaded = loaded.source_version.unwrap().as_str().to_string();
    let (index_state, nonces) = (IndexState::new(), WriteNonceRegistry::new());
    let save = |content: &'static str, version: Option<String>| {
        write_page_body_shared(
            space_str.clone(),
            "Page.md".into(),
            content.into(),
            None,
            version,
            &index_state.core,
            updates().core(),
            &nonces,
            None,
            |mut paths| async {
                paths.push(PathBuf::from(space));
                Ok(paths)
            },
        )
    };

    let saved = save("Draft\n", Some(loaded.clone())).await.unwrap();
    // The editor reads its baseline next to the page fields.
    let read =
        serde_json::to_value(PageRead::from(store::read(&space_str, "Page.md").unwrap())).unwrap();
    assert_eq!(read["body"], "Draft\n");
    assert_eq!(read["meta"]["title"], "Page");
    assert_eq!(
        read["source_version"].as_str(),
        saved.source_version.as_deref()
    );

    // An external edit after the load makes the loaded baseline stale; the
    // draft is not written and the file keeps the external bytes.
    std::fs::write(space.join("Page.md"), "---\ntitle: Page\n---\nExternal\n").unwrap();
    let stale = save("Late draft\n", saved.source_version.clone())
        .await
        .unwrap_err();
    assert!(matches!(stale, AppError::SourceStale { ref path } if path == "Page.md"));
    let wire = serde_json::to_value(&stale).unwrap();
    assert_eq!(wire["kind"], "source_stale");
    assert_eq!(wire["path"], "Page.md");
    assert!(
        std::fs::read_to_string(space.join("Page.md"))
            .unwrap()
            .ends_with("External\n")
    );

    // A save without a baseline, such as a metadata save, is not compared.
    save("Unversioned\n", None).await.unwrap();
}

/// DF-269 R7: the restore of a gone Page asks for access to its path and,
/// when the repository refuses, creates neither the folders nor the file.
#[tokio::test]
async fn restore_page_file_is_refused_by_repository_access_before_writing() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path().canonicalize().unwrap();
    write_tree_config(&tmp, vec![], vec![]);
    std::fs::create_dir_all(space.join(".git")).unwrap();
    let space_str = space.to_string_lossy().into_owned();
    let (index_state, nonces) = (IndexState::new(), WriteNonceRegistry::new());
    let restore = |authorize: Result<(), AppError>| {
        let expected = space.join("docs/a.md");
        restore_page_file_shared(
            space_str.clone(),
            "docs/a.md".into(),
            "---\ntitle: A\n---\nKept edit\n".into(),
            Some(space_str.clone()),
            &index_state.core,
            updates().core(),
            &nonces,
            None,
            move |paths: Vec<PathBuf>| async move {
                assert_eq!(paths, vec![expected]);
                authorize.map(|()| paths)
            },
        )
    };

    let denied = restore(Err(AppError::RepositoryAccessDenied {
        repository_id: "root".into(),
        status: "read_only".into(),
        reason: "test".into(),
        blockers: Vec::new(),
    }))
    .await
    .unwrap_err();

    assert!(
        matches!(denied, AppError::RepositoryAccessDenied { .. }),
        "{denied:?}"
    );
    assert_eq!(
        serde_json::to_value(&denied).unwrap()["kind"],
        "repository_access_denied"
    );
    assert!(!space.join("docs").exists());
    assert!(nonces.take_metadata(&space.join("docs/a.md")).is_none());

    let restored = restore(Ok(())).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(space.join("docs/a.md")).unwrap(),
        "---\ntitle: A\n---\nKept edit\n"
    );
    let page = store::read(&space_str, "docs/a.md").unwrap();
    assert_eq!(
        restored.source_version.as_deref(),
        page.source_version.as_ref().map(|version| version.as_str())
    );
}

#[tokio::test]
async fn df_251_project_link_validation_reports_definition_targets() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path();
    fs::create_dir_all(project.join(".svode")).unwrap();
    fs::create_dir_all(project.join("docs")).unwrap();
    fs::write(project.join("Plan.md"), "Plan.\n").unwrap();
    fs::write(
        project.join("docs/Index.md"),
        "---\ntitle: Index\n---\n[Plan][p], [Gone][g] and [inline](../Plan.md)\n\n> [p]: <../Plan.md#Next> \"Title\"\n\n[g]: Nope%20Here.md\n",
    )
    .unwrap();
    let state = IndexState::new();

    let validation = validate_project_links(&state.core, project, project, "docs/Index.md")
        .await
        .unwrap()
        .into_iter()
        .map(|item| (item.url, item.exists))
        .collect::<Vec<_>>();

    assert_eq!(
        validation,
        vec![
            ("../Plan.md".to_string(), true),
            ("Nope Here.md".to_string(), false),
        ]
    );
}

/// DF-237 R4: the page schema and the Collection item reads carry the
/// other item that holds the same `unique_id` number.
#[tokio::test]
async fn collection_item_reads_carry_the_item_with_the_same_unique_id_number() {
    let tmp = TempDir::new().unwrap();
    let root = &tmp.path().canonicalize().unwrap();
    let space = root.to_str().unwrap();
    let state = IndexState::new();
    write_tree_config(&tmp, vec![], vec![]);
    for (path, content) in [
        (
            "tasks/schema.yaml",
            "columns:\n  - { name: Key, type: unique_id, prefix: T, next: 4 }\nviews:\n  - { type: table, name: Table }\n",
        ),
        ("tasks/README.md", "---\ntitle: Tasks\n---\n"),
        ("tasks/a.md", "---\ntitle: From A\nKey: 3\n---\n"),
        ("tasks/b.md", "---\ntitle: From B\nKey: 3\n---\n"),
        ("tasks/c.md", "---\ntitle: From C\nKey: 1\n---\n"),
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), content).unwrap();
        index::update::update_page(&state, root, &root.join(path))
            .await
            .unwrap();
    }
    // An open project registers its Space directory.
    state.open_project(root).await.unwrap();

    let schema = |path: &'static str| {
        let state = &state;
        async move {
            let read = pages::page_schema_read(&state.core, space, path)
                .await
                .unwrap()
                .unwrap();
            serde_json::to_value(read).unwrap()
        }
    };
    let a = schema("tasks/a.md").await;
    assert_eq!(a["collectionRootPath"], "tasks");
    assert_eq!(
        a["uniqueIdDuplicate"],
        serde_json::json!({ "path": "tasks/b.md", "title": "From B" })
    );
    assert!(
        schema("tasks/c.md")
            .await
            .get("uniqueIdDuplicate")
            .is_none()
    );

    let target = read::target_for_space(&state.core, space.to_string(), None)
        .await
        .unwrap();
    let actors = crate::actors::ActorCatalogState::new();
    let items = read::items_for_view(&state.core, &actors, None, &target, "tasks", "Table", None)
        .await
        .unwrap();
    let items = serde_json::to_value(items).unwrap();
    let marks = items
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["path"].as_str().unwrap().to_string(),
                item.get("unique_id_duplicate").cloned(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        marks["tasks/a.md"],
        Some(serde_json::json!({ "path": "tasks/b.md", "title": "From B" }))
    );
    assert_eq!(
        marks["tasks/b.md"],
        Some(serde_json::json!({ "path": "tasks/a.md", "title": "From A" }))
    );
    assert_eq!(marks["tasks/c.md"], None);
    assert_eq!(items[0]["meta"]["title"], "From A");
}

/// `delete_content` plans and deletes through the shared core path: a
/// child Space path addressed through the root Space is refused before
/// access is requested or anything is removed, and the child Space with
/// its repository stays whole.
#[tokio::test]
async fn delete_content_through_the_root_space_refuses_a_child_space_path() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for (path, content) in [
        (
            ".svode/config.json",
            r#"{"name":"Root","spaces":[{"id":"eng","path":"eng"}]}"#,
        ),
        ("README.md", "---\ntitle: Root\n---\n"),
        ("eng/.svode/config.json", r#"{"name":"Eng"}"#),
        ("eng/.git/HEAD", "ref: refs/heads/main\n"),
        ("eng/README.md", "---\ntitle: Eng\n---\n"),
        ("eng/Spec.md", "---\ntitle: Spec\n---\n"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let space = root.to_str().unwrap();
    let state = IndexState::new();

    for path in ["eng/README.md", "eng/Spec.md", "eng"] {
        let planned = structural::delete_mutation_paths(space, Some(space), path)
            .map_err(AppError::from)
            .expect_err(path);
        assert!(
            matches!(&planned, AppError::PathInOtherSpace { space_id, .. } if space_id == "eng"),
            "{path}: {planned:?}"
        );
        let deleted = structural::delete(
            space,
            path,
            Some(space),
            &state.core,
            updates().core(),
            None,
        )
        .await
        .expect_err(path);
        assert!(
            matches!(&deleted, AppError::PathInOtherSpace { space_id, .. } if space_id == "eng"),
            "{path}: {deleted:?}"
        );
    }

    for path in [
        "eng/.svode/config.json",
        "eng/.git/HEAD",
        "eng/README.md",
        "eng/Spec.md",
    ] {
        assert!(root.join(path).is_file(), "{path}");
    }
}

/// The schema, property, view and template commands prepare their change
/// through the shared core mutation: a Collection or item of a child Space
/// addressed through the root Space is refused with `PathInOtherSpace`
/// before access is requested or anything is written, and the same change
/// through the child Space applies.
#[test]
fn schema_and_view_commands_through_the_root_space_refuse_a_child_space_collection() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for (path, content) in [
        (
            ".svode/config.json",
            r#"{"name":"Root","spaces":[{"id":"eng","path":"eng"}]}"#,
        ),
        ("README.md", "---\ntitle: Root\n---\n"),
        ("eng/.svode/config.json", r#"{"name":"Eng"}"#),
        ("eng/.git/HEAD", "ref: refs/heads/main\n"),
        ("eng/README.md", "---\ntitle: Eng\n---\n"),
        (
            "eng/Tasks/schema.yaml",
            "columns:\n  - name: Priority\n    type: select\n    options:\n      - { name: High }\n  - { name: Key, type: unique_id, prefix: T, next: 1 }\nviews:\n  - { type: table, name: Table }\n",
        ),
        ("eng/Tasks/README.md", "---\ntitle: Tasks\n---\n"),
        ("eng/Tasks/Item.md", "---\ntitle: Item\nExtra: x\n---\n"),
        ("eng/Tasks/.templates/basic.md", "---\ntitle: Basic\n---\n"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let space = root.to_str().unwrap();
    let eng = root.join("eng");
    let snapshot = || {
        ["schema.yaml", "Item.md", "README.md"]
            .map(|name| fs::read(eng.join("Tasks").join(name)).unwrap())
    };
    let before = snapshot();
    let column: Column = serde_norway::from_str("{ name: Extra, type: text }").unwrap();
    let option: PropertyOption = serde_norway::from_str("{ name: Low }").unwrap();
    let view: View = serde_norway::from_str("{ type: table, name: Board }").unwrap();
    let patch = || serde_norway::from_str::<serde_norway::Value>("{ name: Grid }").unwrap();

    let refusals: Vec<(&str, Result<(), svode_core::collections::CollectionError>)> = vec![
        (
            "add_schema_column",
            engine::prepare_add_schema_column(space, "eng/Tasks", column.clone(), Some(space))
                .map(drop),
        ),
        (
            "change_schema_type",
            engine::prepare_change_schema_type(
                space,
                "eng/Tasks",
                "Priority",
                PropertyType::Text,
                None,
                Some(space),
            )
            .map(drop),
        ),
        (
            "assign_unique_id",
            engine::prepare_assign_unique_id(space, "eng/Tasks/Item.md").map(drop),
        ),
        (
            "add_option",
            engine::prepare_add_option(space, "eng/Tasks", "Priority".into(), option.clone())
                .map(drop),
        ),
        (
            "promote_orphan",
            engine::prepare_promote_orphan(
                space,
                "eng/Tasks",
                "eng/Tasks/Item.md".into(),
                "Extra".into(),
            )
            .map(drop),
        ),
        (
            "add_view",
            engine::prepare_add_view(space, "eng/Tasks", view.clone(), None).map(drop),
        ),
        (
            "update_view",
            engine::prepare_update_view(space, "eng/Tasks", "Table", patch()).map(drop),
        ),
        (
            "set_default_template",
            templates::prepare_set_default(space, "eng/Tasks", Some("basic".into())).map(drop),
        ),
        (
            "reorder_templates",
            templates::prepare_reorder(space, "eng/Tasks", vec!["basic".into()]).map(drop),
        ),
    ];
    for (command, result) in refusals {
        let error = result.map_err(AppError::from).expect_err(command);
        assert!(
            matches!(&error, AppError::PathInOtherSpace { space_id, .. } if space_id == "eng"),
            "{command}: {error:?}"
        );
    }
    assert_eq!(snapshot(), before);

    // Through the child Space the same changes apply.
    let eng_space = eng.to_str().unwrap();
    engine::prepare_add_schema_column(eng_space, "Tasks", column, Some(space))
        .unwrap()
        .apply()
        .unwrap();
    engine::prepare_add_view(eng_space, "Tasks", view, None)
        .unwrap()
        .apply()
        .unwrap();
    engine::prepare_update_view(eng_space, "Tasks", "Table", patch())
        .unwrap()
        .apply()
        .unwrap();
    let schema = fs::read_to_string(eng.join("Tasks/schema.yaml")).unwrap();
    for name in ["name: Extra", "name: Board", "name: Grid"] {
        assert!(schema.contains(name), "{name}: {schema}");
    }
}

#[tokio::test]
async fn structural_outcomes_name_the_source_in_the_disk_spelling() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path().to_str().unwrap();
    std::fs::write(tmp.path().join("Probe.md"), "").unwrap();
    let case_insensitive = tmp.path().join("probe.md").exists();
    std::fs::remove_file(tmp.path().join("Probe.md")).unwrap();
    if !case_insensitive {
        // A case-sensitive file system does not find the path.
        return;
    }
    std::fs::create_dir_all(tmp.path().join("Target/Inner")).unwrap();
    std::fs::write(tmp.path().join("Target/Inner/.gitkeep"), "").unwrap();
    std::fs::write(tmp.path().join("Page.md"), "---\ntitle: Page\n---\nbody").unwrap();
    std::fs::create_dir(tmp.path().join("Solo")).unwrap();
    std::fs::write(tmp.path().join("Solo/README.md"), "---\ntitle: Solo\n---\n").unwrap();
    let state = IndexState::new();

    let renamed = structural::rename(
        space,
        "target/inner",
        "target/Renamed",
        None,
        &state.core,
        updates().core(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(renamed.old_path, "Target/Inner");
    assert_eq!(renamed.new_path, "Target/Renamed");

    let moved = structural::move_page(
        space,
        "page.md",
        "target",
        None,
        &state.core,
        updates().core(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(moved.old_path, "Page.md");
    assert_eq!(moved.new_path, "Target/Page.md");

    let leaf = structural::convert_to_leaf(
        space,
        "solo/readme.md",
        None,
        &state.core,
        updates().core(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(leaf.old_path, "Solo/README.md");
    assert_eq!(leaf.page.path, "Solo.md");

    for name in ["Folder.md", "Gone.md"] {
        std::fs::write(tmp.path().join(name), "---\ntitle: T\n---\n").unwrap();
    }
    let folder = structural::convert_to_folder(
        space,
        "FOLDER.md",
        None,
        &state.core,
        updates().core(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(folder.old_path, "Folder.md");
    assert_eq!(folder.page.path, "Folder/README.md");

    assert_eq!(
        delete_for_test(&tmp, "gone.md").await.source_path,
        "Gone.md"
    );
}

/// Project with the child Spaces `dela` and `atlas`: `atlas/Cross.md` links
/// the leaf `dela/Ideas/X.md`.
fn two_space_project(root: &Path) {
    std::fs::write(
        root.join(".svode/config.json"),
        r#"{"name":"Root","spaces":[{"id":"dela","path":"dela"},{"id":"atlas","path":"atlas"}]}"#,
    )
    .unwrap();
    for (path, source) in [
        ("dela/.svode/config.json", r#"{"name":"dela"}"#),
        ("atlas/.svode/config.json", r#"{"name":"atlas"}"#),
        ("dela/Ideas/X.md", "---\ntitle: X\n---\n"),
        (
            "atlas/Cross.md",
            "---\ntitle: Cross\n---\n[X](../dela/Ideas/X.md)\n",
        ),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    for repository in [root.to_path_buf(), root.join("dela"), root.join("atlas")] {
        std::fs::create_dir_all(repository.join(".git")).unwrap();
    }
}

fn page_create_under_leaf(dela: &Path, project: &Path) -> svode_core::page::create::PageCreate {
    svode_core::page::create::PageCreate {
        space: dela.to_string_lossy().into_owned(),
        parent_path: Some("Ideas/X.md".into()),
        title: "Child".into(),
        body: None,
        icon: None,
        description: None,
        cover: None,
        properties: None,
        contextual_defaults: true,
        allocate_unique_title: false,
        as_readme: false,
        project: Some(project.to_string_lossy().into_owned()),
        publish_projection: true,
    }
}

#[tokio::test]
async fn page_create_under_a_leaf_versions_the_conversion_the_creation_and_the_other_space() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join(".svode")).unwrap();
    two_space_project(&root);
    let dela = root.join("dela");
    let atlas = root.join("atlas");
    let runtime = Arc::new(svode_core::git::state::GitRuntime::new());
    let autocommit = AutocommitService::new(runtime.clone(), Arc::new(QuietHost));
    let index_state = IndexState::new();
    for id in ["dela", "atlas"] {
        index_state
            .core
            .upsert_space(
                &root,
                id,
                id,
                svode_core::index::resolver::SpaceStatus::Ready,
                None,
            )
            .await;
    }

    // A refused repository of the other Space registers nothing.
    let refused = atlas.clone();
    let error = structural::create_page(
        page_create_under_leaf(&dela, &root),
        &index_state.core,
        updates().core(),
        Some(&autocommit),
        |paths| async move {
            if paths.iter().any(|path| path.starts_with(&refused)) {
                Err(AppError::General("atlas is read-only".into()))
            } else {
                Ok(paths)
            }
        },
    )
    .await;
    assert!(error.is_err());
    assert!(dela.join("Ideas/X.md").is_file());
    assert!(runtime.pending().peek_under(&root).is_empty());

    let outcome = structural::create_page(
        page_create_under_leaf(&dela, &root),
        &index_state.core,
        updates().core(),
        Some(&autocommit),
        |paths| async move { Ok(paths) },
    )
    .await
    .unwrap();
    assert_eq!(outcome.page.path, "Ideas/X/Child.md");
    assert!(outcome.changed_paths.contains(&atlas.join("Cross.md")));

    let ops = |space: &Path| {
        runtime
            .pending()
            .peek_under(space)
            .into_iter()
            .filter(|item| item.space == space)
            .map(|item| (item.change.map(|change| change.op), item.paths))
            .collect::<Vec<_>>()
    };
    let in_dela = ops(&dela);
    assert!(
        in_dela
            .iter()
            .any(|(op, _)| matches!(op, Some(StructuralOp::ConvertToFolder(name)) if name == "X")),
        "{in_dela:?}"
    );
    assert!(
        in_dela.iter().any(
            |(op, paths)| matches!(op, Some(StructuralOp::Create(name)) if name == "Child.md")
                && paths.contains(&dela.join("Ideas/X/Child.md"))
        ),
        "{in_dela:?}"
    );
    let in_atlas = ops(&atlas);
    assert!(
        in_atlas
            .iter()
            .any(|(_, paths)| paths.contains(&atlas.join("Cross.md"))),
        "{in_atlas:?}"
    );
}

/// A host that allows every mutation and delivers nothing.
pub(crate) struct QuietHost;

impl svode_core::git::transfer::TransferObserver for QuietHost {}

impl svode_core::git::host::GitHost for QuietHost {
    fn authorize_repository<'a>(
        &'a self,
        _: &'a Path,
    ) -> svode_core::git::host::HostFuture<'a, Result<(), svode_core::git::GitError>> {
        Box::pin(async { Ok(()) })
    }

    fn authorize_paths<'a>(
        &'a self,
        _: Vec<PathBuf>,
    ) -> svode_core::git::host::HostFuture<'a, Result<(), svode_core::git::GitError>> {
        Box::pin(async { Ok(()) })
    }

    fn invalidate_repository_access<'a>(
        &'a self,
        _: &'a svode_core::git::cli::GitCli,
        _: &'a Path,
    ) -> svode_core::git::host::HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn record_write_evidence<'a>(
        &'a self,
        _: &'a svode_core::git::cli::GitCli,
        _: &'a Path,
    ) -> svode_core::git::host::HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn refresh_synced_repository<'a>(
        &'a self,
        _: &'a svode_core::git::cli::GitCli,
        _: &'a Path,
    ) -> svode_core::git::host::HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn invalidate_actor_space<'a>(
        &'a self,
        _: &'a Path,
    ) -> svode_core::git::host::HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn publish_commit(&self, _: &Path, _: &Path) {}

    fn schedule_auto_sync(&self, _: &Path) {}

    fn publish_sync_state(
        &self,
        _: &Path,
        _: bool,
        _: bool,
        _: Option<&svode_core::git::flow::SyncReport>,
        _: Option<&svode_core::git::operations::SharedError>,
    ) {
    }

    fn publish_publication(
        &self,
        _: &Path,
        _: &str,
        _: Option<&svode_core::git::flow::ParentPublication>,
    ) {
    }
}
