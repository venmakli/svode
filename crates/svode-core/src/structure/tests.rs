use std::fs;
use std::path::Path;

use sqlx::SqlitePool;
use tempfile::TempDir;

use crate::index::IndexKey;
use crate::index::backlinks::BacklinkIndex;
use crate::index::state::IndexRuntimeState;
use crate::index::update;
use crate::page::dates::SystemGitDateExecutor;
use crate::page::test_support::update_state;

use super::ops::{
    StructureRuntime, rebase_legacy_source_after_move, rebase_legacy_source_tree_after_move,
    rebase_project_source_tree_after_move,
};

fn runtime<'a>(index: &'a IndexRuntimeState) -> StructureRuntime<'a, SystemGitDateExecutor> {
    StructureRuntime {
        index,
        updates: update_state(),
        git_dates: None,
        commits: None,
    }
}

async fn indexed_paths(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar::<_, String>("SELECT file_path FROM pages ORDER BY file_path")
        .fetch_all(pool)
        .await
        .expect("indexed paths")
}

#[test]
fn rebase_legacy_source_after_move_updates_content_and_source_identity() {
    let tmp = TempDir::new().unwrap();
    let index = BacklinkIndex::new();
    fs::write(tmp.path().join("Source.md"), "See [Target](Target.md).\n").unwrap();
    fs::write(tmp.path().join("Target.md"), "Target\n").unwrap();
    index.build(tmp.path()).unwrap();

    fs::create_dir_all(tmp.path().join("Moved")).unwrap();
    fs::rename(
        tmp.path().join("Source.md"),
        tmp.path().join("Moved").join("Source.md"),
    )
    .unwrap();

    let changed = rebase_legacy_source_after_move(
        tmp.path().to_str().unwrap(),
        &index,
        "Source.md",
        "Moved/Source.md",
    )
    .unwrap();

    assert!(changed);
    assert_eq!(
        fs::read_to_string(tmp.path().join("Moved").join("Source.md")).unwrap(),
        "See [Target](../Target.md).\n"
    );
    let backlinks = index.get_backlinks("Target.md");
    assert_eq!(backlinks.len(), 1);
    assert_eq!(backlinks[0].source_path, "Moved/Source.md");
    assert!(
        index
            .get_backlinks("Target.md")
            .iter()
            .all(|item| item.source_path != "Source.md")
    );
}

#[test]
fn rebase_legacy_source_tree_after_move_preserves_internal_moved_targets() {
    let tmp = TempDir::new().unwrap();
    let index = BacklinkIndex::new();
    fs::create_dir_all(tmp.path().join("Folder")).unwrap();
    fs::write(
        tmp.path().join("Folder").join("Source.md"),
        "See [Sibling](Sibling.md) and [Outside](../Outside.md).\n",
    )
    .unwrap();
    fs::write(tmp.path().join("Folder").join("Sibling.md"), "Sibling\n").unwrap();
    fs::write(tmp.path().join("Outside.md"), "Outside\n").unwrap();
    index.build(tmp.path()).unwrap();

    fs::create_dir_all(tmp.path().join("Archive")).unwrap();
    fs::rename(
        tmp.path().join("Folder"),
        tmp.path().join("Archive").join("Folder"),
    )
    .unwrap();

    rebase_legacy_source_tree_after_move(
        tmp.path().to_str().unwrap(),
        &index,
        "Folder",
        "Archive/Folder",
    )
    .unwrap();

    assert_eq!(
        fs::read_to_string(tmp.path().join("Archive").join("Folder").join("Source.md")).unwrap(),
        "See [Sibling](Sibling.md) and [Outside](../../Outside.md).\n"
    );
    let moved_internal_backlinks = index.get_backlinks("Archive/Folder/Sibling.md");
    assert_eq!(moved_internal_backlinks.len(), 1);
    assert_eq!(
        moved_internal_backlinks[0].source_path,
        "Archive/Folder/Source.md"
    );
    let outside_backlinks = index.get_backlinks("Outside.md");
    assert_eq!(outside_backlinks.len(), 1);
    assert_eq!(outside_backlinks[0].source_path, "Archive/Folder/Source.md");
    assert!(index.get_backlinks("Folder/Sibling.md").is_empty());
}

#[tokio::test]
async fn moved_collection_tree_replaces_descendant_index_paths() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path();
    let state = IndexRuntimeState::default();
    fs::create_dir_all(space.join("Old collection")).unwrap();
    fs::write(
        space.join("Old collection").join("schema.yaml"),
        "columns: []\n",
    )
    .unwrap();
    fs::write(
        space.join("Old collection").join("README.md"),
        "---\ntitle: Old collection\n---\n",
    )
    .unwrap();
    fs::write(
        space.join("Old collection").join("Item.md"),
        "---\ntitle: Item\n---\n",
    )
    .unwrap();
    for path in ["Old collection/README.md", "Old collection/Item.md"] {
        update::publish_managed_path(
            &state,
            update_state(),
            None::<&SystemGitDateExecutor>,
            space,
            &space.join(path),
        )
        .await
        .unwrap();
    }
    let pool = state
        .get_or_create(&IndexKey::Root(space.to_path_buf()))
        .await
        .expect("index pool");

    fs::rename(
        space.join("Old collection"),
        space.join("Renamed collection"),
    )
    .unwrap();
    rebase_project_source_tree_after_move(
        runtime(&state),
        Some(space.to_str().unwrap()),
        space.to_str().unwrap(),
        None,
        "Old collection",
        "Renamed collection",
        "test_collection_rename",
    )
    .await
    .unwrap();

    assert_eq!(
        indexed_paths(&pool).await,
        vec![
            "Renamed collection/Item.md".to_string(),
            "Renamed collection/README.md".to_string(),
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
}

#[tokio::test]
async fn content_reorder_no_op_does_not_create_order_source() {
    let dir = TempDir::new().expect("space");
    fs::write(dir.path().join("a.md"), "a").expect("a");
    fs::write(dir.path().join("b.md"), "b").expect("b");

    let outcome = crate::content_tree::reorder_content(
        dir.path().to_str().expect("utf8 path"),
        "",
        vec!["a.md".to_string(), "b.md".to_string()],
    )
    .expect("reorder");

    assert!(!outcome.changed);
    assert!(!dir.path().join(".svode/order.json").exists());
}

#[tokio::test]
async fn content_reorder_rejects_a_stale_child_set() {
    let dir = TempDir::new().expect("space");
    fs::write(dir.path().join("a.md"), "a").expect("a");
    fs::write(dir.path().join("b.md"), "b").expect("b");

    let error = crate::content_tree::reorder_content(
        dir.path().to_str().expect("utf8 path"),
        "",
        vec!["a.md".to_string(), "a.md".to_string()],
    )
    .expect_err("duplicate paths");

    assert!(error.to_string().contains("duplicate paths"));
    assert!(!dir.path().join(".svode/order.json").exists());
    let _ = Path::new(".");
}

#[tokio::test]
async fn unreadable_order_is_kept_by_content_changes_and_refuses_reorder() {
    use crate::content_tree::{ContentTreeError, list_tree_children, reorder_content};
    use crate::page::store;

    let dir = TempDir::new().expect("space");
    let space = dir.path().to_str().expect("utf8 path");
    fs::write(dir.path().join("b.md"), "---\ntitle: B\n---\n").expect("b");
    fs::write(dir.path().join("a.md"), "---\ntitle: A\n---\n").expect("a");
    fs::create_dir_all(dir.path().join("folder")).expect("folder");
    fs::write(
        dir.path().join("folder/README.md"),
        "---\ntitle: Folder\n---\n",
    )
    .expect("readme");
    fs::create_dir_all(dir.path().join(".svode")).expect("svode dir");
    let order_path = dir.path().join(".svode/order.json");
    let conflicted = "{\n<<<<<<< HEAD\n  \".\": [\"folder\", \"b.md\", \"a.md\"]\n=======\n  \".\": [\"folder\", \"a.md\", \"b.md\"]\n>>>>>>> origin/main\n}\n";
    fs::write(&order_path, conflicted).expect("order");

    let created = store::create(space, None, "Created").expect("create");
    store::create_folder(space, None, "Bare").expect("create folder");
    let renamed = store::write(
        space,
        &created.path,
        "",
        Some("Renamed"),
        None,
        None,
        None,
        None,
        false,
    )
    .expect("rename by title")
    .new_path
    .expect("renamed path");
    store::rename(space, "Bare", "Bare renamed").expect("rename folder");
    store::move_page_with_project(dir.path(), "b.md", "folder", None, None).expect("move");
    store::delete(space, "a.md", None).expect("delete");
    assert_eq!(fs::read_to_string(&order_path).expect("order"), conflicted);

    let children = list_tree_children(space, None).expect("tree");
    let names = children
        .iter()
        .map(|child| child.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["Bare renamed", "folder", renamed.as_str()]);

    let ordered = children
        .iter()
        .rev()
        .map(|child| child.path.clone())
        .collect::<Vec<_>>();
    let error = reorder_content(space, "", ordered).expect_err("reorder refused");
    assert!(matches!(error, ContentTreeError::UnreadableOrder(ref path) if *path == order_path));
    assert!(error.to_string().contains(".svode/order.json"));
    assert_eq!(fs::read_to_string(&order_path).expect("order"), conflicted);
}

/// Records every structural history registration of an operation.
#[derive(Default)]
struct RecordingSink(std::sync::Mutex<Vec<std::path::PathBuf>>);

impl super::StructuralCommitSink for RecordingSink {
    fn schedule(
        &self,
        _: &Path,
        _: &Path,
        _: crate::git::pending::StructuralChange,
        paths: Vec<std::path::PathBuf>,
    ) {
        self.0.lock().unwrap().extend(paths);
    }

    fn commit_now<'a>(
        &'a self,
        _: &'a Path,
        _: &'a Path,
        paths: Vec<std::path::PathBuf>,
        _: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        self.0.lock().unwrap().extend(paths);
        Box::pin(async {})
    }
}

/// Every file of the tree with its bytes, so a refusal is shown to change
/// nothing on disk.
fn tree_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.push((
                    path.strip_prefix(root).unwrap().display().to_string(),
                    Vec::new(),
                ));
                dirs.push(path);
            } else {
                let rel = path.strip_prefix(root).unwrap().display().to_string();
                files.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    files.sort();
    files
}

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

fn rename_target_fixture() -> TempDir {
    let tmp = TempDir::new().unwrap();
    write_tree(
        tmp.path(),
        &[
            (
                ".svode/config.json",
                "{\"name\":\"Root\",\"spaces\":[{\"id\":\"child\",\"path\":\"child\"}]}",
            ),
            ("README.md", "---\ntitle: Root\n---\n"),
            ("AGENTS.md", "Agent instructions\n"),
            (
                "Leaf.md",
                "---\ntitle: Leaf\n---\nSee [Doc](Doc/README.md).\n",
            ),
            ("Doc/README.md", "---\ntitle: Doc\n---\n"),
            ("Doc/Child.md", "---\ntitle: Child\n---\n"),
            ("Tasks/schema.yaml", "columns: []\n"),
            ("Tasks/README.md", "---\ntitle: Tasks\n---\n"),
            ("Tasks/Item.md", "---\ntitle: Item\n---\n"),
            (
                "Tasks/Folder item/README.md",
                "---\ntitle: Folder item\n---\n",
            ),
            ("App/app.yaml", "runtime: static\n"),
            ("Notes/photo.png", "png"),
            ("Notes/brief.pdf", "pdf"),
            ("child/.svode/config.json", "{\"name\":\"Child\"}"),
            ("child/README.md", "---\ntitle: Child\n---\n"),
            (".assets/image.png", "png"),
        ],
    );
    tmp
}

const TITLED_TARGETS: &[(&str, crate::page::TitledContent)] = &[
    ("Leaf.md", crate::page::TitledContent::Page),
    ("Doc", crate::page::TitledContent::Page),
    ("Doc/README.md", crate::page::TitledContent::Page),
    ("Tasks/Item.md", crate::page::TitledContent::CollectionItem),
    (
        "Tasks/Folder item",
        crate::page::TitledContent::CollectionItem,
    ),
    (
        "Tasks/Folder item/README.md",
        crate::page::TitledContent::CollectionItem,
    ),
    ("Tasks", crate::page::TitledContent::Collection),
    ("Tasks/README.md", crate::page::TitledContent::Collection),
];

const UNSUPPORTED_TARGETS: &[&str] = &[
    "Notes/photo.png",
    "Notes/brief.pdf",
    "App/app.yaml",
    "README.md",
    "AGENTS.md",
    "child",
    "child/README.md",
    ".assets",
    ".assets/image.png",
];

fn renamed_sibling(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((parent, name)) => format!("{parent}/Renamed {name}"),
        None => format!("Renamed {path}"),
    }
}

#[tokio::test]
async fn rename_by_path_refuses_titled_and_unsupported_targets_without_changes() {
    use crate::page::PageError;

    let tmp = rename_target_fixture();
    let space = tmp.path().to_str().unwrap();
    let state = IndexRuntimeState::default();
    let sink = RecordingSink::default();
    let before = tree_snapshot(tmp.path());

    for (path, kind) in TITLED_TARGETS {
        let runtime = StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        };
        let error = super::rename(space, path, &renamed_sibling(path), Some(space), runtime)
            .await
            .expect_err(path);
        assert!(
            matches!(&error, PageError::TitleRenameRequired { path: refused, kind: refused_kind }
                if refused == path && refused_kind == kind),
            "{path}: {error:?}"
        );
    }
    for path in UNSUPPORTED_TARGETS {
        let runtime = StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        };
        let error = super::rename(space, path, &renamed_sibling(path), Some(space), runtime)
            .await
            .expect_err(path);
        assert!(
            matches!(&error, PageError::UnsupportedRenameTarget { path: refused } if refused == path),
            "{path}: {error:?}"
        );
    }
    let missing = super::rename(space, "Missing", "Other", Some(space), runtime(&state))
        .await
        .expect_err("missing");
    assert!(matches!(missing, PageError::FileNotFound(ref path) if path == "Missing"));

    assert_eq!(tree_snapshot(tmp.path()), before);
    assert!(sink.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rename_plan_refuses_a_target_before_planning() {
    use crate::page::PageError;

    let tmp = rename_target_fixture();
    let space = tmp.path().to_str().unwrap();
    let state = IndexRuntimeState::default();

    let page = super::rename_mutation_paths(&state, space, Some(space), "Leaf.md", "Plan.md")
        .await
        .expect_err("page");
    assert!(matches!(page, PageError::TitleRenameRequired { .. }));
    let file = super::rename_mutation_paths(
        &state,
        space,
        Some(space),
        "Notes/photo.png",
        "Notes/cover.png",
    )
    .await
    .expect_err("file");
    assert!(matches!(file, PageError::UnsupportedRenameTarget { .. }));
    let moved = super::rename_mutation_paths(&state, space, Some(space), "Notes", "Doc/Notes")
        .await
        .expect_err("parent change");
    assert!(moved.to_string().contains("cannot change parent"));
    let planned = super::rename_mutation_paths(&state, space, None, "Notes", "Archive")
        .await
        .expect("bare folder plan");
    assert!(planned.contains(&tmp.path().to_path_buf()));
}

#[tokio::test]
async fn bare_folder_rename_changes_case_and_refuses_portable_collisions() {
    use crate::page::PageError;

    let tmp = TempDir::new().unwrap();
    let space = tmp.path().to_str().unwrap();
    write_tree(
        tmp.path(),
        &[
            ("notes/a.md", "---\ntitle: A\n---\n"),
            ("Archive/b.md", "---\ntitle: B\n---\n"),
            ("Caf\u{e9}/c.md", "---\ntitle: C\n---\n"),
            ("App/app.yaml", "runtime: static\n"),
        ],
    );
    let state = IndexRuntimeState::default();
    let names = || {
        let mut names = fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        names.sort();
        names
    };

    super::rename(space, "notes", "Notes", None, runtime(&state))
        .await
        .expect("case-only rename");
    assert!(names().contains(&"Notes".to_string()), "{:?}", names());
    assert!(!names().contains(&"notes".to_string()), "{:?}", names());
    assert!(tmp.path().join("Notes/a.md").is_file());

    let before = tree_snapshot(tmp.path());
    for taken in ["Archive", "archive", "ARCHIVE", "Cafe\u{301}"] {
        let error = super::rename(space, "Notes", taken, None, runtime(&state))
            .await
            .expect_err(taken);
        assert!(
            matches!(&error, PageError::FileAlreadyExists(path) if path == taken),
            "{taken}: {error:?}"
        );
    }
    assert_eq!(tree_snapshot(tmp.path()), before);

    super::rename(space, "App", "Site", None, runtime(&state))
        .await
        .expect("an App folder has no title");
    assert!(tmp.path().join("Site/app.yaml").is_file());
}

/// DF-260 R1: a Collection without a README has no title and takes the
/// checks of a folder without one, before planning and in the operation;
/// a Collection with a README still asks for a title change.
#[tokio::test]
async fn a_collection_without_readme_takes_the_checks_of_a_folder_without_a_title() {
    use crate::page::PageError;

    let tmp = rename_target_fixture();
    write_tree(
        tmp.path(),
        &[
            ("Shelf/schema.yaml", "columns: []\n"),
            ("Shelf/Item.md", "---\ntitle: Item\n---\n"),
            ("Rack/a.md", "---\ntitle: A\n---\n"),
        ],
    );
    let space = tmp.path().to_str().unwrap();
    let state = IndexRuntimeState::default();
    let before = tree_snapshot(tmp.path());

    for taken in ["Rack", "rack", "RACK", "Doc"] {
        let error = super::rename(space, "Shelf", taken, None, runtime(&state))
            .await
            .expect_err(taken);
        assert!(
            matches!(&error, PageError::FileAlreadyExists(path) if path == taken),
            "{taken}: {error:?}"
        );
    }
    let in_child = super::rename(space, "Shelf", "child", None, runtime(&state))
        .await
        .expect_err("child Space root");
    assert!(
        matches!(&in_child, PageError::PathInOtherSpace { path, space_id }
            if path == "child" && space_id == "child"),
        "{in_child:?}"
    );
    let planned_in_child =
        super::rename_mutation_paths(&state, space, Some(space), "Shelf", "child")
            .await
            .expect_err("child Space root before planning");
    assert!(
        matches!(planned_in_child, PageError::PathInOtherSpace { .. }),
        "{planned_in_child:?}"
    );
    let titled = super::rename(space, "Tasks", "Todo", None, runtime(&state))
        .await
        .expect_err("Collection with a README");
    assert!(
        matches!(&titled, PageError::TitleRenameRequired { path, kind }
            if path == "Tasks" && *kind == crate::page::TitledContent::Collection),
        "{titled:?}"
    );
    assert_eq!(tree_snapshot(tmp.path()), before);

    super::rename_mutation_paths(&state, space, Some(space), "Shelf", "Box")
        .await
        .expect("plan of a Collection without a README");
    let renamed = super::rename(space, "Shelf", "shelf", None, runtime(&state))
        .await
        .expect("case-only rename");
    assert_eq!(renamed.new_path, "shelf");
    let names = fs::read_dir(tmp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect::<Vec<_>>();
    assert!(names.contains(&"shelf".to_string()), "{names:?}");
    assert!(!names.contains(&"Shelf".to_string()), "{names:?}");
    assert!(tmp.path().join("shelf/schema.yaml").is_file());
    assert!(!tmp.path().join("shelf/README.md").exists());
}

#[tokio::test]
async fn turning_a_leaf_into_a_folder_refuses_a_taken_folder_name_with_its_space_relative_path() {
    use crate::page::PageError;

    let tmp = TempDir::new().unwrap();
    let space = tmp.path().to_str().unwrap();
    write_tree(
        tmp.path(),
        &[
            ("Docs/Plan.md", "---\ntitle: Plan\n---\n"),
            ("Docs/Plan/Ship.md", "---\ntitle: Ship\n---\n"),
        ],
    );
    let state = IndexRuntimeState::default();
    let before = tree_snapshot(tmp.path());

    let error = super::convert_to_folder(space, "Docs/Plan.md", None, runtime(&state))
        .await
        .expect_err("taken folder name");

    assert!(
        matches!(&error, PageError::FileAlreadyExists(path) if path == "Docs/Plan"),
        "{error:?}"
    );
    assert_eq!(tree_snapshot(tmp.path()), before);
}

/// Project whose child Space `alpha` holds `Area` with Collections at depth 1
/// (`Area/Tasks`) and 2 (`Area/Sub/Deep`), referenced by a two-way relation
/// of the same Space, by the root Space and by the sibling Space `beta`.
/// `Area` is a folder Page when `folder_page`, a bare folder otherwise.
fn nested_collections_project(root: &Path, folder_page: bool) -> std::path::PathBuf {
    use crate::page::test_support::scaffold_space;

    scaffold_space(root, "Root");
    fs::write(
        root.join(".svode/config.json"),
        r#"{"name":"Root","spaces":[{"id":"alpha","path":"spaces/alpha"},{"id":"beta","path":"spaces/beta"}]}"#,
    )
    .unwrap();
    let alpha = root.join("spaces/alpha");
    scaffold_space(&alpha, "alpha");
    scaffold_space(&root.join("spaces/beta"), "beta");
    for repository in [root, &alpha, &root.join("spaces/beta")] {
        fs::create_dir_all(repository.join(".git")).unwrap();
    }
    let files = [
        (
            "spaces/alpha/Area/Tasks/schema.yaml",
            "columns:\n  - name: Decisions\n    type: relation\n    relation: Decisions\n    two_way: Task\n",
        ),
        (
            "spaces/alpha/Area/Tasks/README.md",
            "---\ntitle: Tasks\n---\n",
        ),
        (
            "spaces/alpha/Area/Tasks/Item.md",
            "---\ntitle: Item\nDecisions: [Decision.md]\n---\n",
        ),
        ("spaces/alpha/Area/Sub/Deep/schema.yaml", "columns: []\n"),
        (
            "spaces/alpha/Area/Sub/Deep/README.md",
            "---\ntitle: Deep\n---\n",
        ),
        (
            "spaces/alpha/Area/Sub/Deep/Leaf.md",
            "---\ntitle: Leaf\n---\n",
        ),
        (
            "spaces/alpha/Decisions/schema.yaml",
            "columns:\n  - name: Task\n    type: relation\n    relation: Area/Tasks\n    two_way: Decisions\n  - name: Deep\n    type: relation\n    relation: Area/Sub/Deep\n",
        ),
        (
            "spaces/alpha/Decisions/README.md",
            "---\ntitle: Decisions\n---\n",
        ),
        (
            "spaces/alpha/Decisions/Decision.md",
            "---\ntitle: Decision\nTask: [Item.md]\nDeep: [Leaf.md]\n---\n",
        ),
        (
            "spaces/alpha/.svode/order.json",
            r#"{".":["Area","Decisions"],"Area":["Sub","Tasks"],"Area/Sub":["Deep"],"Area/Tasks":["Item.md"]}"#,
        ),
        (
            "Refs/schema.yaml",
            "columns:\n  - name: Task\n    type: relation\n    relation: Area/Tasks\n    relation_scope:\n      type: space\n      id: alpha\n",
        ),
        ("Refs/README.md", "---\ntitle: Refs\n---\n"),
        ("Refs/Ref.md", "---\ntitle: Ref\nTask: [Item.md]\n---\n"),
        (
            "spaces/beta/Refs/schema.yaml",
            "columns:\n  - name: Deep\n    type: relation\n    relation: Area/Sub/Deep\n    relation_scope:\n      type: space\n      id: alpha\n",
        ),
        ("spaces/beta/Refs/README.md", "---\ntitle: Refs\n---\n"),
        (
            "spaces/beta/Refs/Ref.md",
            "---\ntitle: Ref\nDeep: [Leaf.md]\n---\n",
        ),
    ];
    for (path, content) in files {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), content).unwrap();
    }
    if folder_page {
        fs::write(alpha.join("Area/README.md"), "---\ntitle: Area\n---\n").unwrap();
    }
    alpha
}

fn relation_targets(schema: &Path) -> Vec<String> {
    let schema: crate::collections::engine::CollectionSchema =
        serde_norway::from_str(&fs::read_to_string(schema).unwrap()).unwrap();
    schema
        .columns
        .into_iter()
        .filter_map(|column| column.relation)
        .collect()
}

/// Every schema that pointed into `Area` points into `moved` instead, the
/// moved Collections keep their own relations, order keys of the whole tree
/// moved and the integrity check of each Space is clean.
fn assert_nested_collections_moved(root: &Path, moved: &str) {
    let alpha = root.join("spaces/alpha");
    assert_eq!(
        relation_targets(&alpha.join("Decisions/schema.yaml")),
        vec![format!("{moved}/Tasks"), format!("{moved}/Sub/Deep")]
    );
    assert_eq!(
        relation_targets(&root.join("Refs/schema.yaml")),
        vec![format!("{moved}/Tasks")]
    );
    assert_eq!(
        relation_targets(&root.join("spaces/beta/Refs/schema.yaml")),
        vec![format!("{moved}/Sub/Deep")]
    );
    assert_eq!(
        relation_targets(&alpha.join(moved).join("Tasks/schema.yaml")),
        vec!["Decisions".to_string()]
    );
    let order: std::collections::HashMap<String, Vec<String>> =
        serde_json::from_str(&fs::read_to_string(alpha.join(".svode/order.json")).unwrap())
            .unwrap();
    assert_eq!(order[&format!("{moved}")], vec!["Sub", "Tasks"]);
    assert_eq!(order[&format!("{moved}/Sub")], vec!["Deep"]);
    assert_eq!(order[&format!("{moved}/Tasks")], vec!["Item.md"]);
    assert!(
        order
            .keys()
            .all(|key| key != "Area" && !key.starts_with("Area/")),
        "{order:?}"
    );
    let project = root.to_str().unwrap();
    for space in [alpha.clone(), root.to_path_buf(), root.join("spaces/beta")] {
        let report = crate::collections::engine::validate_collection_integrity_with_project(
            space.to_str().unwrap(),
            None,
            Some(project),
        )
        .unwrap();
        assert!(
            report.errors.is_empty(),
            "{}: {:?}",
            space.display(),
            report.errors
        );
    }
}

fn nested_collection_schema_paths(root: &Path) -> [std::path::PathBuf; 3] {
    [
        root.join("spaces/alpha/Decisions/schema.yaml"),
        root.join("Refs/schema.yaml"),
        root.join("spaces/beta/Refs/schema.yaml"),
    ]
}

#[tokio::test]
async fn renaming_a_folder_rewrites_relation_schemas_of_nested_collections() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let alpha = nested_collections_project(root, false);
    let state = IndexRuntimeState::default();
    let project = root.to_str().unwrap();

    let plan = super::plan::move_mutation_paths(
        &state,
        alpha.to_str().unwrap(),
        Some(project),
        "Area",
        "Zone",
    )
    .await
    .unwrap();
    for schema in nested_collection_schema_paths(root) {
        assert!(
            plan.contains(&schema),
            "{} not in {plan:?}",
            schema.display()
        );
    }

    super::rename(
        alpha.to_str().unwrap(),
        "Area",
        "Zone",
        Some(project),
        runtime(&state),
    )
    .await
    .unwrap();

    assert!(!alpha.join("Area").exists());
    let order: std::collections::HashMap<String, Vec<String>> =
        serde_json::from_str(&fs::read_to_string(alpha.join(".svode/order.json")).unwrap())
            .unwrap();
    assert_eq!(order["."], vec!["Zone", "Decisions"]);
    assert_nested_collections_moved(root, "Zone");
}

/// DF-260 R2: renaming a Collection without a README rewrites the relation
/// schemas of the project that target it, in its Space, the root and other
/// Spaces, rebases its order and leaves the relation values resolvable.
#[tokio::test]
async fn renaming_a_collection_without_readme_rewrites_relation_schemas_across_spaces() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let alpha = nested_collections_project(root, false);
    fs::remove_file(alpha.join("Area/Tasks/README.md")).unwrap();
    let state = IndexRuntimeState::default();
    let project = root.to_str().unwrap();

    let plan = super::rename_mutation_paths(
        &state,
        alpha.to_str().unwrap(),
        Some(project),
        "Area/Tasks",
        "Area/Todo",
    )
    .await
    .unwrap();
    for schema in [
        alpha.join("Decisions/schema.yaml"),
        root.join("Refs/schema.yaml"),
    ] {
        assert!(
            plan.contains(&schema),
            "{} not in {plan:?}",
            schema.display()
        );
    }

    super::rename(
        alpha.to_str().unwrap(),
        "Area/Tasks",
        "Area/Todo",
        Some(project),
        runtime(&state),
    )
    .await
    .unwrap();

    assert!(!alpha.join("Area/Tasks").exists());
    assert!(!alpha.join("Area/Todo/README.md").exists());
    assert_eq!(
        relation_targets(&alpha.join("Decisions/schema.yaml")),
        vec!["Area/Todo".to_string(), "Area/Sub/Deep".to_string()]
    );
    assert_eq!(
        relation_targets(&root.join("Refs/schema.yaml")),
        vec!["Area/Todo".to_string()]
    );
    assert_eq!(
        relation_targets(&root.join("spaces/beta/Refs/schema.yaml")),
        vec!["Area/Sub/Deep".to_string()]
    );
    assert_eq!(
        relation_targets(&alpha.join("Area/Todo/schema.yaml")),
        vec!["Decisions".to_string()]
    );
    let order: std::collections::HashMap<String, Vec<String>> =
        serde_json::from_str(&fs::read_to_string(alpha.join(".svode/order.json")).unwrap())
            .unwrap();
    assert_eq!(order["Area"], vec!["Sub", "Todo"]);
    assert_eq!(order["Area/Todo"], vec!["Item.md"]);
    assert!(!order.contains_key("Area/Tasks"), "{order:?}");
    for space in [alpha.clone(), root.to_path_buf(), root.join("spaces/beta")] {
        let report = crate::collections::engine::validate_collection_integrity_with_project(
            space.to_str().unwrap(),
            None,
            Some(project),
        )
        .unwrap();
        assert!(
            report.errors.is_empty(),
            "{}: {:?}",
            space.display(),
            report.errors
        );
    }
}

#[tokio::test]
async fn moving_a_folder_rewrites_relation_schemas_of_nested_collections() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let alpha = nested_collections_project(root, false);
    fs::create_dir_all(alpha.join("Archive")).unwrap();
    let state = IndexRuntimeState::default();
    let project = root.to_str().unwrap();

    let plan = super::plan::move_mutation_paths(
        &state,
        alpha.to_str().unwrap(),
        Some(project),
        "Area",
        "Archive/Area",
    )
    .await
    .unwrap();
    for schema in nested_collection_schema_paths(root) {
        assert!(
            plan.contains(&schema),
            "{} not in {plan:?}",
            schema.display()
        );
    }

    let moved = super::move_page(
        alpha.to_str().unwrap(),
        "Area",
        "Archive",
        Some(project),
        runtime(&state),
    )
    .await
    .unwrap()
    .new_path;

    assert_eq!(moved, "Archive/Area");
    assert_nested_collections_moved(root, "Archive/Area");
}

#[tokio::test]
async fn renaming_a_folder_page_by_title_rewrites_relation_schemas_of_nested_collections() {
    use crate::page::nonce::WriteNonceRegistry;
    use crate::page::write::{PageWrite, write};

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let alpha = nested_collections_project(root, true);
    let state = IndexRuntimeState::default();
    let nonces = WriteNonceRegistry::new();
    let authorized = std::sync::Mutex::new(Vec::new());

    let outcome = write(
        PageWrite {
            space: alpha.to_str().unwrap(),
            path: "Area/README.md",
            content: "",
            title: Some("Zone"),
            icon: None,
            extra: None,
            metadata: None,
            field_batch: None,
            skip_rename: false,
            project: Some(root.to_str().unwrap()),
            source_version: None,
        },
        crate::page::test_support::runtime(&state, &nonces),
        |paths| {
            authorized.lock().unwrap().extend(paths.clone());
            async move { Ok::<_, crate::page::PageError>(paths) }
        },
    )
    .await
    .unwrap();

    assert_eq!(outcome.result.new_path.as_deref(), Some("Zone/README.md"));
    let authorized = authorized.into_inner().unwrap();
    for schema in nested_collection_schema_paths(root) {
        assert!(
            authorized.contains(&schema),
            "{} not in {authorized:?}",
            schema.display()
        );
    }
    assert_nested_collections_moved(root, "Zone");
}

#[tokio::test]
async fn a_structural_plan_in_a_submodule_space_authorizes_the_parent_gitlink() {
    let Some(cli) = crate::git::state::detected_cli() else {
        return;
    };
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    cli.exec(root, &["init", "-q"]).await.unwrap();
    fs::create_dir_all(root.join(".svode")).unwrap();
    fs::write(
        root.join(".svode/config.json"),
        r#"{"name":"Root","spaces":[{"id":"a","path":"spaces/a"}]}"#,
    )
    .unwrap();
    let space = root.join("spaces/a");
    crate::page::test_support::scaffold_space(&space, "a");
    fs::create_dir_all(space.join(".git")).unwrap();
    fs::create_dir_all(space.join("Notes")).unwrap();
    fs::write(space.join("Notes/Page.md"), "---\ntitle: Page\n---\n").unwrap();
    fs::write(space.join("Link.md"), "[Page](Notes/Page.md)\n").unwrap();
    let state = IndexRuntimeState::default();
    state
        .upsert_space(
            root,
            "a",
            "spaces/a",
            crate::index::resolver::SpaceStatus::Ready,
            None,
        )
        .await;
    let (space, project) = (space.to_str().unwrap(), root.to_str().unwrap());
    let plan = async |from: &str, to: &str| {
        super::move_mutation_paths(&state, space, Some(project), from, to)
            .await
            .unwrap()
    };
    let independent = [
        plan("Notes", "Ideas").await,
        plan("Notes/Page.md", "Page.md").await,
    ];
    for paths in &independent {
        assert!(!paths.contains(&root.to_path_buf()), "{paths:?}");
    }

    fs::write(
        root.join(".gitmodules"),
        "[submodule \"spaces/a\"]\n\tpath = spaces/a\n\turl = https://example.invalid/a.git\n",
    )
    .unwrap();
    let submodule = [
        plan("Notes", "Ideas").await,
        plan("Notes/Page.md", "Page.md").await,
    ];

    // The rename and the move gain only the parent gitlink, the Project
    // repository the title rename of the same Space authorizes.
    let gitlink = crate::git::ops::submodule_parent(Some(project), space)
        .await
        .unwrap()
        .expect("submodule parent");
    assert_eq!(gitlink, root);
    for (before, after) in independent.iter().zip(&submodule) {
        let mut expected = before.clone();
        expected.push(gitlink.clone());
        expected.sort();
        assert_eq!(after, &expected);
    }
}

#[tokio::test]
async fn df_154_move_rename_and_conversion_rewrite_percent_encoded_links() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let space = root.to_str().unwrap();
    fs::create_dir_all(root.join(".svode")).unwrap();
    fs::create_dir_all(root.join("notes")).unwrap();
    fs::create_dir_all(root.join("tasks")).unwrap();
    fs::write(
        root.join("Roadmap Draft.md"),
        "---\ntitle: Roadmap Draft\n---\n[План](%D0%9F%D0%BB%D0%B0%D0%BD.md)\n",
    )
    .unwrap();
    fs::write(root.join("План.md"), "---\ntitle: План\n---\n").unwrap();
    fs::write(root.join("Index.md"), "[R](Roadmap%20Draft.md)\n").unwrap();
    fs::write(root.join("tasks/Ship.md"), "[R](../Roadmap%20Draft.md)\n").unwrap();
    let state = IndexRuntimeState::default();

    let moved = super::ops::move_page(
        space,
        "Roadmap Draft.md",
        "notes",
        Some(space),
        runtime(&state),
    )
    .await
    .unwrap()
    .new_path;
    assert_eq!(moved, "notes/Roadmap Draft.md");
    assert_eq!(
        fs::read_to_string(root.join("Index.md")).unwrap(),
        "[R](notes/Roadmap%20Draft.md)\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("tasks/Ship.md")).unwrap(),
        "[R](../notes/Roadmap%20Draft.md)\n"
    );
    assert!(
        fs::read_to_string(root.join("notes/Roadmap Draft.md"))
            .unwrap()
            .ends_with("[План](../%D0%9F%D0%BB%D0%B0%D0%BD.md)\n")
    );

    let modified = super::ops::rename(space, "notes", "Old Notes", Some(space), runtime(&state))
        .await
        .unwrap()
        .modified_paths;
    assert!(
        modified.iter().any(|path| path == "Index.md"),
        "{modified:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join("Index.md")).unwrap(),
        "[R](Old%20Notes/Roadmap%20Draft.md)\n"
    );

    super::ops::convert_to_folder(
        space,
        "Old Notes/Roadmap Draft.md",
        Some(space),
        runtime(&state),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("tasks/Ship.md")).unwrap(),
        "[R](../Old%20Notes/Roadmap%20Draft/README.md)\n"
    );
    assert!(
        fs::read_to_string(root.join("Old Notes/Roadmap Draft/README.md"))
            .unwrap()
            .ends_with("[План](../../%D0%9F%D0%BB%D0%B0%D0%BD.md)\n")
    );
}

/// Records each structural history registration with its Space and whether
/// it went through `commit_now`, the registration of an operation that
/// allocated `unique_id` values.
#[derive(Default)]
struct GroupSink(std::sync::Mutex<Vec<(bool, std::path::PathBuf, Vec<std::path::PathBuf>)>>);

impl GroupSink {
    fn take(&self) -> Vec<(bool, std::path::PathBuf, Vec<std::path::PathBuf>)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl super::StructuralCommitSink for GroupSink {
    fn schedule(
        &self,
        _: &Path,
        space: &Path,
        _: crate::git::pending::StructuralChange,
        paths: Vec<std::path::PathBuf>,
    ) {
        self.0
            .lock()
            .unwrap()
            .push((false, space.to_path_buf(), paths));
    }

    fn commit_now<'a>(
        &'a self,
        _: &'a Path,
        space: &'a Path,
        paths: Vec<std::path::PathBuf>,
        _: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        self.0
            .lock()
            .unwrap()
            .push((true, space.to_path_buf(), paths));
        Box::pin(async {})
    }
}

/// Source files of the tree with their bytes, without the device-local state
/// (`.svode/local.json`, `write.lock`, `variables.*`, `*.db*`) the index
/// repair and the document name lock write.
fn source_snapshot(root: &Path) -> Vec<(String, String)> {
    tree_snapshot(root)
        .into_iter()
        .filter(|(path, _)| {
            let local = path.strip_prefix(".svode/").is_some_and(|name| {
                name == "local.json"
                    || name == "write.lock"
                    || name.starts_with("variables.")
                    || name.contains(".db")
            });
            !local
        })
        .map(|(path, bytes)| (path, String::from_utf8_lossy(&bytes).to_string()))
        .collect()
}

/// Inline Project Space: the bare folder `Area` holds the Collection
/// `Area/Tasks` with `nested_items`, whose item `Item.md` is a relation target
/// of `Decisions` and the link target of `Link.md`; `Area/Tasks/Sub` is an
/// empty folder.
fn relation_target_space(root: &Path) {
    crate::page::test_support::scaffold_space(root, "Root");
    fs::create_dir_all(root.join(".git")).unwrap();
    write_tree(
        root,
        &[
            (
                "Area/Tasks/schema.yaml",
                "nested_items: true\ncolumns: []\n",
            ),
            ("Area/Tasks/README.md", "---\ntitle: Tasks\n---\n"),
            (
                "Area/Tasks/Item.md",
                "---\ntitle: Item\n---\nSee [Decision](../../Decisions/Decision.md).\n",
            ),
            (
                "Decisions/schema.yaml",
                "columns:\n  - name: Task\n    type: relation\n    relation: Area/Tasks\n",
            ),
            ("Decisions/README.md", "---\ntitle: Decisions\n---\n"),
            (
                "Decisions/Decision.md",
                "---\ntitle: Decision\nTask: [Item.md]\n---\n",
            ),
            ("Link.md", "See [Item](Area/Tasks/Item.md).\n"),
            (
                ".svode/order.json",
                r#"{".":["Area","Decisions","Link.md"],"Area/Tasks":["Item.md"]}"#,
            ),
        ],
    );
    fs::create_dir_all(root.join("Area/Tasks/Sub")).unwrap();
}

fn assert_contains_all(paths: &[std::path::PathBuf], root: &Path, expected: &[&str]) {
    for path in expected {
        assert!(paths.contains(&root.join(path)), "{path} not in {paths:?}");
    }
}

#[tokio::test]
async fn rename_and_move_register_every_changed_file_in_one_group() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    relation_target_space(root);
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    let sink = GroupSink::default();
    let runtime = || StructureRuntime {
        commits: Some(&sink),
        ..runtime(&state)
    };

    let modified = super::rename(space, "Area", "Zone", Some(space), runtime())
        .await
        .unwrap()
        .modified_paths;
    assert_eq!(modified, vec!["Link.md".to_string()]);
    let groups = sink.take();
    assert_eq!(groups.len(), 1, "{groups:?}");
    let (now, owner, paths) = &groups[0];
    assert!(!now);
    assert_eq!(owner, root);
    assert_contains_all(
        paths,
        root,
        &[
            "Area",
            "Zone",
            "Area/Tasks/Item.md",
            "Zone/Tasks/Item.md",
            "Link.md",
            "Decisions/schema.yaml",
            ".svode/order.json",
        ],
    );
    assert!(!paths.contains(&root.join("Decisions/Decision.md")));
    assert_eq!(
        relation_targets(&root.join("Decisions/schema.yaml")),
        vec!["Zone/Tasks".to_string()]
    );

    let moved = super::move_page(
        space,
        "Zone/Tasks/Item.md",
        "Zone/Tasks/Sub",
        Some(space),
        runtime(),
    )
    .await
    .unwrap()
    .new_path;
    assert_eq!(moved, "Zone/Tasks/Sub/Item.md");
    assert!(
        fs::read_to_string(root.join("Decisions/Decision.md"))
            .unwrap()
            .contains("Sub/Item.md")
    );
    let groups = sink.take();
    assert_eq!(groups.len(), 1, "{groups:?}");
    let (now, owner, paths) = &groups[0];
    assert!(!now);
    assert_eq!(owner, root);
    assert_contains_all(
        paths,
        root,
        &[
            "Zone/Tasks/Item.md",
            "Zone/Tasks/Sub/Item.md",
            "Decisions/Decision.md",
            "Link.md",
            ".svode/order.json",
        ],
    );
    assert!(!paths.contains(&root.join("Decisions/schema.yaml")));
}

/// DF-260 R2: a Collection without a README renamed by path registers every
/// changed file in one pending group, creates no README and keeps relation
/// values and links working.
#[tokio::test]
async fn a_collection_without_readme_renamed_by_path_registers_one_group() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    relation_target_space(root);
    fs::remove_file(root.join("Area/Tasks/README.md")).unwrap();
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    let sink = GroupSink::default();
    let decision = fs::read_to_string(root.join("Decisions/Decision.md")).unwrap();

    let outcome = super::rename(
        space,
        "Area/Tasks",
        "Area/Todo",
        Some(space),
        StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        },
    )
    .await
    .unwrap();

    assert_eq!(outcome.old_path, "Area/Tasks");
    assert_eq!(outcome.new_path, "Area/Todo");
    assert_eq!(outcome.modified_paths, vec!["Link.md".to_string()]);
    assert!(!root.join("Area/Tasks").exists());
    assert!(root.join("Area/Todo/schema.yaml").is_file());
    assert!(root.join("Area/Todo/Item.md").is_file());
    assert!(!root.join("Area/Todo/README.md").exists());
    assert_eq!(
        relation_targets(&root.join("Decisions/schema.yaml")),
        vec!["Area/Todo".to_string()]
    );
    assert_eq!(
        fs::read_to_string(root.join("Decisions/Decision.md")).unwrap(),
        decision
    );
    assert!(
        fs::read_to_string(root.join("Link.md"))
            .unwrap()
            .contains("(Area/Todo/Item.md)")
    );
    let order: std::collections::HashMap<String, Vec<String>> =
        serde_json::from_str(&fs::read_to_string(root.join(".svode/order.json")).unwrap()).unwrap();
    assert_eq!(order["Area/Todo"], vec!["Item.md"]);
    assert!(!order.contains_key("Area/Tasks"), "{order:?}");
    let groups = sink.take();
    assert_eq!(groups.len(), 1, "{groups:?}");
    let (now, owner, paths) = &groups[0];
    assert!(!now);
    assert_eq!(owner, root);
    assert_contains_all(
        paths,
        root,
        &[
            "Area/Tasks",
            "Area/Todo",
            "Area/Tasks/Item.md",
            "Area/Todo/Item.md",
            "Link.md",
            "Decisions/schema.yaml",
            ".svode/order.json",
        ],
    );
    let report = crate::collections::engine::validate_collection_integrity_with_project(
        space,
        None,
        Some(space),
    )
    .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

#[tokio::test]
async fn a_move_with_unique_ids_registers_the_whole_changed_set_in_one_group() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    crate::page::test_support::scaffold_space(root, "Root");
    fs::create_dir_all(root.join(".git")).unwrap();
    write_tree(
        root,
        &[
            (
                "Tasks/schema.yaml",
                "columns:\n  - { name: Key, type: unique_id, prefix: ISSUE, next: 4 }\n",
            ),
            ("Tasks/README.md", "---\ntitle: Tasks\n---\n"),
            ("Loose.md", "---\ntitle: Loose\n---\n"),
            ("Link.md", "See [Loose](Loose.md).\n"),
        ],
    );
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    let sink = GroupSink::default();

    super::move_page(
        space,
        "Loose.md",
        "Tasks",
        Some(space),
        StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        },
    )
    .await
    .unwrap()
    .new_path;

    assert!(
        fs::read_to_string(root.join("Tasks/Loose.md"))
            .unwrap()
            .contains("Key: 4")
    );
    let groups = sink.take();
    assert_eq!(groups.len(), 1, "{groups:?}");
    let (now, owner, paths) = &groups[0];
    assert!(now);
    assert_eq!(owner, root);
    assert_contains_all(
        paths,
        root,
        &[
            "Loose.md",
            "Tasks/Loose.md",
            "Tasks/schema.yaml",
            "Link.md",
            ".svode/order.json",
        ],
    );
}

/// Runs `operation` with a failure injected at `stage` and asserts that the
/// sources are restored, the injected cause is returned and nothing is
/// registered in history.
async fn assert_failure_restores(
    stage: &'static str,
    operation: impl AsyncFnOnce(
        &str,
        StructureRuntime<'_, SystemGitDateExecutor>,
    ) -> crate::page::PageError,
) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    relation_target_space(root);
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    let sink = GroupSink::default();
    let before = source_snapshot(root);

    crate::page::write::inject_failure(Some(stage), None);
    let error = operation(
        space,
        StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        },
    )
    .await;
    crate::page::write::inject_failure(None, None);

    assert!(
        error
            .to_string()
            .contains(&format!("injected {stage} failure")),
        "{stage}: {error:?}"
    );
    assert_eq!(source_snapshot(root), before, "{stage}");
    assert!(sink.take().is_empty(), "{stage}");
}

#[tokio::test]
async fn a_failed_step_of_a_rename_or_move_restores_the_touched_set() {
    for stage in [
        "move_relations",
        "move_order",
        "move_routing",
        "move_links",
        "move_sources",
    ] {
        assert_failure_restores(stage, async |space, runtime| {
            super::rename(space, "Area", "Zone", Some(space), runtime)
                .await
                .expect_err("injected rename failure")
        })
        .await;
    }
    for stage in [
        "move_order",
        "move_defaults",
        "move_relations",
        "move_routing",
        "move_links",
        "move_sources",
    ] {
        assert_failure_restores(stage, async |space, runtime| {
            super::move_page(
                space,
                "Area/Tasks/Item.md",
                "Area/Tasks/Sub",
                Some(space),
                runtime,
            )
            .await
            .expect_err("injected move failure")
        })
        .await;
        assert_failure_restores(stage, async |space, runtime| {
            fs::create_dir_all(Path::new(space).join("Archive")).unwrap();
            let error = super::move_page(space, "Area", "Archive", Some(space), runtime)
                .await
                .expect_err("injected folder move failure");
            fs::remove_dir(Path::new(space).join("Archive")).unwrap();
            error
        })
        .await;
    }
}

#[tokio::test]
async fn a_failed_case_only_rename_keeps_the_original_name() {
    let tmp = TempDir::new().unwrap();
    let space = tmp.path().to_str().unwrap();
    write_tree(
        tmp.path(),
        &[
            ("notes/a.md", "---\ntitle: A\n---\n"),
            (".svode/order.json", r#"{".":["notes"]}"#),
        ],
    );
    let state = IndexRuntimeState::default();
    let before = source_snapshot(tmp.path());

    crate::page::write::inject_failure(Some("move_order"), None);
    let error = super::rename(space, "notes", "Notes", None, runtime(&state)).await;
    crate::page::write::inject_failure(None, None);

    assert!(error.is_err());
    let names = fs::read_dir(tmp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect::<Vec<_>>();
    assert!(names.contains(&"notes".to_string()), "{names:?}");
    assert!(!names.contains(&"Notes".to_string()), "{names:?}");
    assert_eq!(source_snapshot(tmp.path()), before);
}

#[tokio::test]
async fn an_unrestorable_file_fails_the_rename_with_its_path() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    relation_target_space(root);
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    let sink = GroupSink::default();
    let link = root.join("Link.md");

    let replaced = link.clone();
    crate::page::write::inject_failure(
        Some("move_sources"),
        Some(Box::new(move || {
            fs::remove_file(&replaced).unwrap();
            fs::create_dir(&replaced).unwrap();
        })),
    );
    let error = super::rename(
        space,
        "Area",
        "Zone",
        Some(space),
        StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        },
    )
    .await
    .expect_err("unrestorable link source");
    crate::page::write::inject_failure(None, None);

    match error {
        crate::page::PageError::Recovery { cause, paths } => {
            assert!(cause.contains("injected move_sources failure"), "{cause}");
            assert_eq!(paths, vec![link.display().to_string()]);
        }
        error => panic!("expected recovery, got {error:?}"),
    }
    assert!(root.join("Area/Tasks/Item.md").is_file());
    assert!(!root.join("Zone").exists());
    assert!(sink.take().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn a_read_only_source_fails_the_operation_without_a_false_recovery() {
    use std::os::unix::fs::PermissionsExt;

    for (read_only, rename) in [
        ("Link.md", true),
        (".svode/order.json", true),
        ("Decisions/Decision.md", false),
    ] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        relation_target_space(root);
        let space = root.to_str().unwrap();
        let state = IndexRuntimeState::default();
        let sink = GroupSink::default();
        let path = root.join(read_only);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let before = source_snapshot(root);
        let runtime = StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        };

        let result = if rename {
            super::rename(space, "Area", "Zone", Some(space), runtime)
                .await
                .map(|outcome| outcome.modified_paths)
        } else {
            super::move_page(
                space,
                "Area/Tasks/Item.md",
                "Area/Tasks/Sub",
                Some(space),
                runtime,
            )
            .await
            .map(|outcome| vec![outcome.new_path])
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let error = result.expect_err(read_only);
        assert!(
            !matches!(error, crate::page::PageError::Recovery { .. }),
            "{read_only}: {error:?}"
        );
        assert_eq!(source_snapshot(root), before, "{read_only}");
        assert!(sink.take().is_empty(), "{read_only}");
    }
}

/// Create the Page `Sub` under the leaf item `Area/Tasks/Item.md`.
async fn create_page_under_leaf(
    space: &str,
    state: &IndexRuntimeState,
) -> Result<crate::page::create::PageCreateOutcome, crate::page::PageError> {
    super::create_page(
        crate::page::create::PageCreate {
            space: space.to_string(),
            parent_path: Some("Area/Tasks/Item.md".into()),
            title: "Sub Page".into(),
            body: None,
            icon: None,
            description: None,
            cover: None,
            properties: None,
            contextual_defaults: false,
            allocate_unique_title: false,
            as_readme: false,
            project: Some(space.to_string()),
            publish_projection: true,
        },
        runtime(state),
        |paths| async move { Ok::<_, crate::page::PageError>(paths) },
    )
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn a_read_only_relation_source_fails_a_create_under_a_leaf_without_a_false_recovery() {
    use std::os::unix::fs::PermissionsExt;

    // (Collection create, the conversion fails to move the leaf back)
    for (collection, file_return_fails) in [(false, false), (true, false), (false, true)] {
        let label = format!("collection {collection}, file return fails {file_return_fails}");
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        collection_create_space(root, false);
        let space = root.to_str().unwrap();
        let state = IndexRuntimeState::default();
        let sink = GroupSink::default();
        let decision = root.join("Decisions/Decision.md");
        fs::set_permissions(&decision, fs::Permissions::from_mode(0o444)).unwrap();
        let before = source_snapshot(root);

        if file_return_fails {
            crate::page::write::inject_failure(Some("relations_return"), None);
        }
        let error = if collection {
            create_board_collection(space, &state, &sink)
                .await
                .map(|_| ())
                .unwrap_err()
        } else {
            create_page_under_leaf(space, &state)
                .await
                .map(|_| ())
                .unwrap_err()
        };
        crate::page::write::inject_failure(None, None);
        fs::set_permissions(&decision, fs::Permissions::from_mode(0o644)).unwrap();

        assert!(
            !matches!(error, crate::page::PageError::Recovery { .. })
                && error.to_string().contains("Permission denied"),
            "{label}: {error:?}"
        );
        assert_eq!(source_snapshot(root), before, "{label}");
        assert!(root.join("Area/Tasks/Item.md").is_file(), "{label}");
        assert!(!root.join("Area/Tasks/Item").exists(), "{label}");
        assert!(sink.take().is_empty(), "{label}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_leaf_turned_into_a_folder_reports_the_paths_it_could_not_move_back() {
    use std::os::unix::fs::PermissionsExt;

    for file_return_fails in [false, true] {
        let label = format!("file return fails {file_return_fails}");
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        relation_target_space(root);
        let space = root.to_str().unwrap();
        let state = IndexRuntimeState::default();
        let decision = root.join("Decisions/Decision.md");
        fs::set_permissions(&decision, fs::Permissions::from_mode(0o444)).unwrap();
        let before = source_snapshot(root);

        if file_return_fails {
            crate::page::write::inject_failure(Some("relations_return"), None);
        }
        let result = super::convert_to_folder(space, "Area/Tasks/Item.md", None, runtime(&state))
            .await
            .map(|_| ());
        crate::page::write::inject_failure(None, None);
        fs::set_permissions(&decision, fs::Permissions::from_mode(0o644)).unwrap();

        match result.expect_err(&label) {
            crate::page::PageError::Recovery { cause, paths } if file_return_fails => {
                assert!(cause.contains("Permission denied"), "{label}: {cause}");
                assert_eq!(
                    paths,
                    vec![
                        "Area/Tasks/Item.md".to_string(),
                        "Area/Tasks/Item/README.md".to_string(),
                        "Area/Tasks/Item".to_string(),
                    ],
                    "{label}"
                );
            }
            crate::page::PageError::Io(io) if !file_return_fails => {
                assert_eq!(io.kind(), std::io::ErrorKind::PermissionDenied, "{label}");
                assert_eq!(source_snapshot(root), before, "{label}");
                assert!(!root.join("Area/Tasks/Item").exists(), "{label}");
            }
            error => panic!("{label}: {error:?}"),
        }
    }
}

async fn create_tasks_collection(
    space: &str,
    parent_path: Option<&str>,
    title: &str,
    allocate_unique_title: bool,
) -> Result<super::CollectionCreateOutcome, crate::page::PageError> {
    let state = IndexRuntimeState::default();
    super::create_collection(
        super::CollectionCreate {
            space: space.to_string(),
            parent_path: parent_path.map(str::to_string),
            title: title.to_string(),
            body: None,
            icon: None,
            description: None,
            cover: None,
            schema: crate::collections::engine::default_collection_schema(),
            allocate_unique_title,
            project: None,
        },
        runtime(&state),
        |paths| async move { Ok::<_, crate::page::PageError>(paths) },
    )
    .await
}

/// Files and directories of `prefix` with their bytes.
fn subtree_snapshot(root: &Path, prefix: &str) -> Vec<(String, Vec<u8>)> {
    let subtree = root.join(prefix);
    if subtree.is_file() {
        return vec![(prefix.to_owned(), fs::read(&subtree).unwrap())];
    }

    let mut files = vec![(prefix.to_owned(), Vec::new())];
    files.extend(
        tree_snapshot(&subtree)
            .into_iter()
            .map(|(path, contents)| (format!("{prefix}/{path}"), contents)),
    );
    files
}

/// Names of the direct children of `parent` that portably match `name`.
fn portable_neighbors(parent: &Path, name: &str) -> Vec<String> {
    let key = crate::page::filename::portable_component_key(name);
    let mut names = fs::read_dir(parent)
        .unwrap()
        .map(|item| item.unwrap().file_name().to_string_lossy().to_string())
        .filter(|component| crate::page::filename::portable_component_key(component) == key)
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[tokio::test]
async fn collection_create_takes_a_suffix_when_a_neighbor_has_its_portable_name() {
    // (neighbor files, parent, neighbor path)
    let cases: [(&[(&str, &str)], Option<&str>, &str); 5] = [
        (
            &[("tasks/Ship.md", "---\ntitle: Ship\n---\n")],
            None,
            "tasks",
        ),
        (
            &[("Tasks/Ship.md", "---\ntitle: Ship\n---\n")],
            None,
            "Tasks",
        ),
        (
            &[
                ("tasks/README.md", "---\ntitle: Backlog\n---\nOwner\n"),
                ("tasks/Ship.md", "---\ntitle: Ship\n---\n"),
            ],
            None,
            "tasks",
        ),
        (
            &[("tasks", "plain file without extension\n")],
            None,
            "tasks",
        ),
        (
            &[("projects/tasks/Ship.md", "---\ntitle: Ship\n---\n")],
            Some("projects"),
            "projects/tasks",
        ),
    ];
    for (files, parent, neighbor) in cases {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        crate::page::test_support::scaffold_space(root, "Root");
        fs::create_dir_all(root.join(".git")).unwrap();
        write_tree(root, files);
        let neighbor_name = neighbor.rsplit('/').next().unwrap();
        let mut order = std::collections::BTreeMap::from([(
            parent.unwrap_or(".").to_string(),
            vec![neighbor_name.to_string()],
        )]);
        if root.join(neighbor).is_dir() {
            order.insert(neighbor.to_string(), vec!["Ship.md".to_string()]);
        }
        crate::content_tree::replace_order_sections(root, order).unwrap();
        let neighbor_before = subtree_snapshot(root, neighbor);
        let neighbor_order = crate::content_tree::read_order(root).get(neighbor).cloned();

        let outcome = create_tasks_collection(root.to_str().unwrap(), parent, "Tasks", false)
            .await
            .unwrap_or_else(|error| panic!("{neighbor}: {error:?}"));

        let expected = match parent {
            Some(parent) => format!("{parent}/Tasks-1"),
            None => "Tasks-1".to_string(),
        };
        assert_eq!(outcome.collection_path, expected, "{neighbor}");
        assert_eq!(outcome.collection.path, format!("{expected}/README.md"));
        assert_eq!(outcome.collection.meta.title, "Tasks", "{neighbor}");
        assert!(root.join(&expected).join("schema.yaml").is_file());
        assert!(
            outcome.collection.warnings.iter().any(|warning| {
                warning.kind == "filename_collision_allocated"
                    && warning.path.as_deref() == Some(outcome.collection.path.as_str())
            }),
            "{neighbor}: {:?}",
            outcome.collection.warnings
        );
        assert_eq!(
            subtree_snapshot(root, neighbor),
            neighbor_before,
            "{neighbor}"
        );
        assert_eq!(
            crate::content_tree::read_order(root).get(neighbor).cloned(),
            neighbor_order,
            "{neighbor}"
        );
        let parent_dir = parent.map_or(root.to_path_buf(), |parent| root.join(parent));
        assert_eq!(
            portable_neighbors(&parent_dir, "Tasks"),
            vec![neighbor_name.to_string()],
            "{neighbor}: no second name that differs only in case"
        );
    }
}

#[tokio::test]
async fn collection_create_keeps_the_title_conflict_and_the_page_file_suffix() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    crate::page::test_support::scaffold_space(root, "Root");
    fs::create_dir_all(root.join(".git")).unwrap();
    write_tree(
        root,
        &[
            ("tasks/README.md", "---\ntitle: tasks\n---\n"),
            ("Notes.md", "---\ntitle: Other\n---\n"),
        ],
    );
    let space = root.to_str().unwrap();
    let before = source_snapshot(root);

    let conflict = create_tasks_collection(space, None, "Tasks", false)
        .await
        .unwrap_err();
    assert!(
        matches!(conflict, crate::page::PageError::DocumentNameConflict(_)),
        "{conflict:?}"
    );
    assert_eq!(source_snapshot(root), before);

    let outcome = create_tasks_collection(space, None, "Notes", false)
        .await
        .unwrap();
    assert_eq!(outcome.collection_path, "Notes-1");
    assert_eq!(outcome.collection.meta.title, "Notes");
    assert!(
        outcome
            .collection
            .warnings
            .iter()
            .any(|warning| warning.kind == "filename_collision_allocated")
    );
    assert_eq!(
        fs::read_to_string(root.join("Notes.md")).unwrap(),
        "---\ntitle: Other\n---\n"
    );
}

#[tokio::test]
async fn collection_create_with_a_free_name_reports_no_allocation_warning() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    crate::page::test_support::scaffold_space(root, "Root");
    fs::create_dir_all(root.join(".git")).unwrap();

    let outcome = create_tasks_collection(root.to_str().unwrap(), None, "Tasks", false)
        .await
        .unwrap();

    assert_eq!(outcome.collection_path, "Tasks");
    assert_eq!(outcome.collection.path, "Tasks/README.md");
    assert!(outcome.collection.warnings.is_empty());
}

/// Space of `relation_target_space` plus the Collection `Sprints`, whose
/// column `Board` is a relation when `reverse_conflict` is false and a text
/// column otherwise (design scenario R of DF-221).
fn collection_create_space(root: &Path, reverse_conflict: bool) {
    relation_target_space(root);
    let schema = if reverse_conflict {
        "columns:\n  - { name: Board, type: text }\n"
    } else {
        "columns: []\n"
    };
    write_tree(
        root,
        &[
            ("Sprints/schema.yaml", schema),
            ("Sprints/README.md", "---\ntitle: Sprints\n---\n"),
        ],
    );
}

/// Create the Collection `Board` under the leaf item `Area/Tasks/Item.md`,
/// which `Link.md` links and `Decisions/Decision.md` relates to, with a
/// two-way relation to `Sprints`.
async fn create_board_collection(
    space: &str,
    state: &IndexRuntimeState,
    sink: &GroupSink,
) -> Result<super::CollectionCreateOutcome, crate::page::PageError> {
    let schema = serde_norway::from_str(
        "columns:\n  - name: Sprint\n    type: relation\n    relation: Sprints\n    two_way: Board\nviews: []\n",
    )
    .unwrap();
    super::create_collection(
        super::CollectionCreate {
            space: space.to_string(),
            parent_path: Some("Area/Tasks/Item.md".into()),
            title: "Board".into(),
            body: Some("See [Link](../../../Link.md).\n".into()),
            icon: None,
            description: None,
            cover: None,
            schema,
            allocate_unique_title: false,
            project: Some(space.to_string()),
        },
        StructureRuntime {
            commits: Some(sink),
            ..runtime(state)
        },
        |paths| async move { Ok::<_, crate::page::PageError>(paths) },
    )
    .await
}

/// After a failed create or conversion the sources are those before it,
/// nothing is registered in history and the projection follows the restored
/// leaf `Area/Tasks/Item.md`.
async fn assert_leaf_restored(
    root: &Path,
    state: &IndexRuntimeState,
    sink: &GroupSink,
    before: &[(String, String)],
    label: &str,
) {
    assert_eq!(source_snapshot(root), before, "{label}");
    assert!(sink.take().is_empty(), "{label}");
    let backlinks = state.backlinks_for_space_dir(root).await;
    assert!(
        backlinks
            .get_backlinks("Area/Tasks/Item.md")
            .iter()
            .any(|link| link.source_path == "Link.md"),
        "{label}"
    );
    assert!(
        backlinks
            .get_backlinks("Area/Tasks/Item/README.md")
            .is_empty(),
        "{label}"
    );
    let pool = state
        .get_or_create(&IndexKey::Root(root.to_path_buf()))
        .await
        .unwrap();
    let indexed = indexed_paths(&pool).await;
    assert!(
        indexed.contains(&"Area/Tasks/Item.md".to_string()),
        "{label}: {indexed:?}"
    );
    assert!(
        !indexed
            .iter()
            .any(|path| path.starts_with("Area/Tasks/Item/")),
        "{label}: {indexed:?}"
    );
}

#[tokio::test]
async fn a_failed_step_of_a_collection_create_restores_the_sources_and_the_projection() {
    for stage in ["collection_page", "collection_convert", "collection_schema"] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        collection_create_space(root, false);
        let space = root.to_str().unwrap();
        let state = IndexRuntimeState::default();
        state
            .backlinks_for_space_dir(root)
            .await
            .build(root)
            .unwrap();
        let sink = GroupSink::default();
        let before = source_snapshot(root);

        crate::page::write::inject_failure(Some(stage), None);
        let error = create_board_collection(space, &state, &sink)
            .await
            .unwrap_err();
        crate::page::write::inject_failure(None, None);

        assert!(
            error
                .to_string()
                .contains(&format!("injected {stage} failure")),
            "{stage}: {error:?}"
        );
        assert_leaf_restored(root, &state, &sink, &before, stage).await;
    }
}

#[tokio::test]
async fn a_reverse_column_conflict_restores_the_leaf_parent_its_links_and_relations() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    collection_create_space(root, true);
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    state
        .backlinks_for_space_dir(root)
        .await
        .build(root)
        .unwrap();
    let sink = GroupSink::default();
    let before = source_snapshot(root);

    let error = create_board_collection(space, &state, &sink)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("not a relation"), "{error:?}");
    assert_leaf_restored(root, &state, &sink, &before, "scenario R").await;
}

#[tokio::test]
async fn a_collection_create_with_all_steps_registers_its_history_once_it_succeeds() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    collection_create_space(root, false);
    let state = IndexRuntimeState::default();
    let sink = GroupSink::default();

    let outcome = create_board_collection(root.to_str().unwrap(), &state, &sink)
        .await
        .unwrap();

    assert_eq!(outcome.collection_path, "Area/Tasks/Item/Board");
    assert!(root.join("Area/Tasks/Item/Board/schema.yaml").is_file());
    // The parent conversion rewrote the link and the relation value that a
    // failed create restores.
    assert_ne!(
        fs::read_to_string(root.join("Link.md")).unwrap(),
        "See [Item](Area/Tasks/Item.md).\n"
    );
    assert_ne!(
        fs::read_to_string(root.join("Decisions/Decision.md")).unwrap(),
        "---\ntitle: Decision\nTask: [Item.md]\n---\n"
    );
    assert!(!sink.take().is_empty());
}

/// Turn the leaf item `Area/Tasks/Item.md` into a Collection.
async fn convert_item_to_collection(
    space: &str,
    project: bool,
    state: &IndexRuntimeState,
    sink: &GroupSink,
) -> Result<super::ConvertToCollectionOutcome, crate::page::PageError> {
    super::convert_to_collection(
        space,
        "Area/Tasks/Item.md",
        project.then_some(space),
        StructureRuntime {
            commits: Some(sink),
            ..runtime(state)
        },
    )
    .await
}

#[tokio::test]
async fn a_failed_step_of_a_leaf_conversion_to_a_collection_restores_the_sources_and_the_projection()
 {
    for project in [true, false] {
        for stage in ["convert_folder", "convert_schema", "convert_publish"] {
            let label = format!("project {project}, {stage}");
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            relation_target_space(root);
            let space = root.to_str().unwrap();
            let state = IndexRuntimeState::default();
            state
                .backlinks_for_space_dir(root)
                .await
                .build(root)
                .unwrap();
            let sink = GroupSink::default();
            let before = source_snapshot(root);

            crate::page::write::inject_failure(Some(stage), None);
            let error = convert_item_to_collection(space, project, &state, &sink)
                .await
                .unwrap_err();
            crate::page::write::inject_failure(None, None);

            assert!(
                error
                    .to_string()
                    .contains(&format!("injected {stage} failure")),
                "{label}: {error:?}"
            );
            assert!(!root.join("Area/Tasks/Item").exists(), "{label}");
            assert_leaf_restored(root, &state, &sink, &before, &label).await;
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_read_only_relation_source_fails_a_leaf_conversion_to_a_collection_without_a_change() {
    use std::os::unix::fs::PermissionsExt;

    for (project, file_return_fails) in [(true, false), (false, false), (true, true)] {
        let label = format!("project {project}, file return fails {file_return_fails}");
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        relation_target_space(root);
        let space = root.to_str().unwrap();
        let state = IndexRuntimeState::default();
        let sink = GroupSink::default();
        let decision = root.join("Decisions/Decision.md");
        fs::set_permissions(&decision, fs::Permissions::from_mode(0o444)).unwrap();
        let before = source_snapshot(root);

        // The conversion skips moving the leaf back: the rollback of the
        // Collection conversion moves it.
        if file_return_fails {
            crate::page::write::inject_failure(Some("relations_return"), None);
        }
        let error = convert_item_to_collection(space, project, &state, &sink)
            .await
            .unwrap_err();
        crate::page::write::inject_failure(None, None);
        fs::set_permissions(&decision, fs::Permissions::from_mode(0o644)).unwrap();

        assert!(
            !matches!(error, crate::page::PageError::Recovery { .. })
                && error.to_string().contains("Permission denied"),
            "{label}: {error:?}"
        );
        assert_eq!(source_snapshot(root), before, "{label}");
        assert!(!root.join("Area/Tasks/Item").exists(), "{label}");
        assert!(sink.take().is_empty(), "{label}");
    }
}

#[tokio::test]
async fn an_unrestorable_leaf_fails_its_conversion_to_a_collection_with_only_its_paths() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    relation_target_space(root);
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    let sink = GroupSink::default();
    let leaf = root.join("Area/Tasks/Item.md");

    // A file that takes the leaf's name keeps its README from moving back.
    let blocker = leaf.clone();
    crate::page::write::inject_failure(
        Some("convert_schema"),
        Some(Box::new(move || fs::write(&blocker, "other\n").unwrap())),
    );
    let error = convert_item_to_collection(space, true, &state, &sink)
        .await
        .unwrap_err();
    crate::page::write::inject_failure(None, None);

    match error {
        crate::page::PageError::Recovery { cause, paths } => {
            assert!(cause.contains("injected convert_schema failure"), "{cause}");
            assert_eq!(
                paths,
                vec![
                    root.join("Area/Tasks/Item").display().to_string(),
                    root.join("Area/Tasks/Item/README.md").display().to_string(),
                ]
            );
        }
        error => panic!("expected recovery, got {error:?}"),
    }
    assert!(sink.take().is_empty());
}

#[tokio::test]
async fn a_leaf_conversion_to_a_collection_registers_its_history_once_it_succeeds() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    relation_target_space(root);
    let state = IndexRuntimeState::default();
    let sink = GroupSink::default();

    let outcome = convert_item_to_collection(root.to_str().unwrap(), true, &state, &sink)
        .await
        .unwrap();

    assert_eq!(outcome.collection_path, "Area/Tasks/Item");
    assert!(root.join("Area/Tasks/Item/schema.yaml").is_file());
    assert!(!root.join("Area/Tasks/Item.md").exists());
    assert!(!sink.take().is_empty());
}

#[tokio::test]
async fn a_directory_that_appears_before_the_conversion_fails_it_without_being_touched() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    crate::page::test_support::scaffold_space(&root, "Root");
    fs::create_dir_all(root.join(".git")).unwrap();
    let before = source_snapshot(&root);

    let concurrent = root.clone();
    crate::page::write::inject_effect(
        "collection_page",
        Box::new(move || write_tree(&concurrent, &[("Tasks/Mine.md", "mine\n")])),
    );
    let error = create_tasks_collection(root.to_str().unwrap(), None, "Tasks", false)
        .await
        .unwrap_err();

    assert!(
        matches!(&error, crate::page::PageError::FileAlreadyExists(path) if path == "Tasks"),
        "{error:?}"
    );
    let mut expected = before;
    expected.extend([
        ("Tasks".to_string(), String::new()),
        ("Tasks/Mine.md".to_string(), "mine\n".to_string()),
    ]);
    expected.sort();
    assert_eq!(source_snapshot(&root), expected);
}

#[tokio::test]
async fn a_changed_plan_removes_only_the_page_file_the_create_wrote() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    crate::page::test_support::scaffold_space(&root, "Root");
    fs::create_dir_all(root.join(".git")).unwrap();
    let before = source_snapshot(&root);
    let state = IndexRuntimeState::default();
    let concurrent = root.clone();

    let error = super::create_collection(
        super::CollectionCreate {
            space: root.to_string_lossy().into_owned(),
            parent_path: None,
            title: "Tasks".into(),
            body: None,
            icon: None,
            description: None,
            cover: None,
            schema: crate::collections::engine::default_collection_schema(),
            allocate_unique_title: false,
            project: None,
        },
        runtime(&state),
        |paths| async move {
            // A directory with the planned name appears after the plan, so
            // the Page create allocates the next free name.
            write_tree(&concurrent, &[("Tasks/Mine.md", "mine\n")]);
            Ok::<_, crate::page::PageError>(paths)
        },
    )
    .await
    .unwrap_err();

    assert!(error.to_string().contains("plan changed"), "{error:?}");
    let mut expected = before;
    expected.extend([
        ("Tasks".to_string(), String::new()),
        ("Tasks/Mine.md".to_string(), "mine\n".to_string()),
    ]);
    expected.sort();
    assert_eq!(source_snapshot(&root), expected);
}

#[tokio::test]
async fn service_files_removed_with_a_folder_page_join_its_structural_commit() {
    let tmp = TempDir::new().unwrap();
    crate::page::test_support::scaffold_space(tmp.path(), "Root");
    write_tree(
        tmp.path(),
        &[
            ("Doc/README.md", "---\ntitle: Doc\n---\n"),
            ("Doc/.gitkeep", ""),
        ],
    );
    let space = tmp.path().to_str().unwrap();
    let state = IndexRuntimeState::default();
    let sink = RecordingSink::default();
    let runtime = StructureRuntime {
        commits: Some(&sink),
        ..runtime(&state)
    };

    let outcome = super::convert_to_leaf(space, "Doc/README.md", Some(space), runtime)
        .await
        .unwrap();

    assert_eq!(outcome.page.path, "Doc.md");
    assert_eq!(outcome.removed_paths, vec![tmp.path().join("Doc/.gitkeep")]);
    assert!(!tmp.path().join("Doc").exists());
    assert!(
        sink.0
            .lock()
            .unwrap()
            .contains(&tmp.path().join("Doc/.gitkeep"))
    );
}

#[tokio::test]
async fn df_251_link_plans_include_sources_that_link_only_by_definition() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".svode")).unwrap();
    fs::create_dir_all(root.join("Folder")).unwrap();
    fs::write(root.join("Plan.md"), "Plan.\n").unwrap();
    fs::write(root.join("Folder/Doc.md"), "Doc.\n").unwrap();
    fs::write(root.join("RefOnly.md"), "[Plan][p]\n\n[p]: Plan.md\n").unwrap();
    fs::write(
        root.join("FolderRef.md"),
        "> [Doc][d]\n>\n> [d]: <Folder/Doc.md>\n",
    )
    .unwrap();
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();

    let page = super::backlink_mutation_paths(&state, space, Some(space), "Plan.md", false)
        .await
        .unwrap();
    assert!(page.contains(&root.join("RefOnly.md")), "{page:?}");
    assert!(!page.contains(&root.join("FolderRef.md")), "{page:?}");
    let folder = super::backlink_mutation_paths(&state, space, Some(space), "Folder", true)
        .await
        .unwrap();
    assert!(folder.contains(&root.join("FolderRef.md")), "{folder:?}");
    let moved =
        super::plan::move_mutation_paths(&state, space, Some(space), "Plan.md", "Folder/Plan.md")
            .await
            .unwrap();
    assert!(moved.contains(&root.join("RefOnly.md")), "{moved:?}");
}

#[tokio::test]
async fn df_251_moves_renames_and_conversions_rewrite_and_rebase_definitions() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let space = root.to_str().unwrap();
    fs::create_dir_all(root.join(".svode")).unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::create_dir_all(root.join("notes")).unwrap();
    fs::create_dir_all(root.join("tasks")).unwrap();
    write_tree(
        root,
        &[
            (
                "Plan.md",
                "---\ntitle: Plan\n---\n[o]: Other.md \"Other\"\n",
            ),
            ("Other.md", "---\ntitle: Other\n---\n"),
            ("Index.md", "[Plan][p]\n\n[p]: Plan.md \"Title\"\n"),
            (
                "tasks/Ship.md",
                "> [P][p]\n>\n> [p]:\n> <../Plan.md#goal>\n",
            ),
            ("docs/inner.md", "[x](../Plan.md)\n\n[r]: ../Plan.md\n"),
            ("notes/Sibling.md", "[s]: ../Plan.md\n"),
        ],
    );
    let state = IndexRuntimeState::default();
    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();

    // The moved source rebases its definition like its inline link.
    super::ops::move_page(space, "docs/inner.md", "", Some(space), runtime(&state))
        .await
        .unwrap()
        .new_path;
    assert_eq!(read("inner.md"), "[x](Plan.md)\n\n[r]: Plan.md\n");

    super::ops::move_page(space, "Plan.md", "notes", Some(space), runtime(&state))
        .await
        .unwrap()
        .new_path;
    assert_eq!(
        read("Index.md"),
        "[Plan][p]\n\n[p]: notes/Plan.md \"Title\"\n"
    );
    assert_eq!(
        read("tasks/Ship.md"),
        "> [P][p]\n>\n> [p]:\n> <../notes/Plan.md#goal>\n"
    );
    assert_eq!(
        read("inner.md"),
        "[x](notes/Plan.md)\n\n[r]: notes/Plan.md\n"
    );
    assert_eq!(read("notes/Sibling.md"), "[s]: Plan.md\n");
    assert!(read("notes/Plan.md").ends_with("\n[o]: ../Other.md \"Other\"\n"));

    // A path with a space takes the angle form.
    let modified = super::ops::rename(space, "notes", "Old Notes", Some(space), runtime(&state))
        .await
        .unwrap()
        .modified_paths;
    assert!(
        modified.iter().any(|path| path == "Index.md"),
        "{modified:?}"
    );
    assert_eq!(
        read("Index.md"),
        "[Plan][p]\n\n[p]: <Old Notes/Plan.md> \"Title\"\n"
    );
    assert_eq!(read("Old Notes/Sibling.md"), "[s]: Plan.md\n");

    // A target inside the moved subtree follows it, one outside keeps its
    // absolute path.
    super::ops::move_page(space, "Old Notes", "tasks", Some(space), runtime(&state))
        .await
        .unwrap()
        .new_path;
    assert_eq!(
        read("Index.md"),
        "[Plan][p]\n\n[p]: <tasks/Old Notes/Plan.md> \"Title\"\n"
    );
    assert_eq!(
        read("tasks/Ship.md"),
        "> [P][p]\n>\n> [p]:\n> <Old Notes/Plan.md#goal>\n"
    );
    assert_eq!(read("tasks/Old Notes/Sibling.md"), "[s]: Plan.md\n");
    assert!(read("tasks/Old Notes/Plan.md").ends_with("\n[o]: ../../Other.md \"Other\"\n"));

    super::ops::convert_to_folder(
        space,
        "tasks/Old Notes/Plan.md",
        Some(space),
        runtime(&state),
    )
    .await
    .unwrap();
    assert_eq!(
        read("Index.md"),
        "[Plan][p]\n\n[p]: <tasks/Old Notes/Plan/README.md> \"Title\"\n"
    );
    assert_eq!(read("tasks/Old Notes/Sibling.md"), "[s]: Plan/README.md\n");
    assert!(
        read("tasks/Old Notes/Plan/README.md").ends_with("\n[o]: ../../../Other.md \"Other\"\n")
    );

    super::ops::convert_to_leaf(
        space,
        "tasks/Old Notes/Plan/README.md",
        Some(space),
        runtime(&state),
    )
    .await
    .unwrap();
    assert_eq!(
        read("Index.md"),
        "[Plan][p]\n\n[p]: <tasks/Old Notes/Plan.md> \"Title\"\n"
    );
    assert_eq!(read("tasks/Old Notes/Sibling.md"), "[s]: Plan.md\n");
    assert!(read("tasks/Old Notes/Plan.md").ends_with("\n[o]: ../../Other.md \"Other\"\n"));
}

#[tokio::test]
async fn df_251_a_failed_step_restores_the_sources_with_rewritten_definitions() {
    // A folder rename, a target move and a source move, each failed after
    // its target links and after its source rebase.
    let operations: [(&str, Option<&str>, &str); 3] = [
        ("Area", None, "Zone"),
        ("Area/Tasks/Item.md", Some("Area/Tasks/Sub"), ""),
        ("Area/Ref.md", Some(""), ""),
    ];
    for stage in ["move_links", "move_sources"] {
        for (from, to_parent, rename_to) in operations {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            relation_target_space(root);
            write_tree(
                root,
                &[
                    (
                        "RefOnly.md",
                        "[Item][i]\n\n[i]: <Area/Tasks/Item.md> 'Item'\n",
                    ),
                    (
                        "Area/Ref.md",
                        "---\ntitle: Ref\n---\n[d]: ../Decisions/Decision.md\n",
                    ),
                ],
            );
            let space = root.to_str().unwrap();
            let state = IndexRuntimeState::default();
            let before = source_snapshot(root);

            crate::page::write::inject_failure(Some(stage), None);
            let error = match to_parent {
                None => super::rename(space, from, rename_to, Some(space), runtime(&state))
                    .await
                    .map(|_| ()),
                Some(to_parent) => {
                    super::move_page(space, from, to_parent, Some(space), runtime(&state))
                        .await
                        .map(|_| ())
                }
            }
            .expect_err("injected failure");
            crate::page::write::inject_failure(None, None);

            assert!(
                error
                    .to_string()
                    .contains(&format!("injected {stage} failure")),
                "{stage} {from}: {error:?}"
            );
            assert_eq!(source_snapshot(root), before, "{stage} {from}");
        }
    }
}

/// `.gitignore` with a user line and the exact local rules of `paths`.
fn gitignore_with_local_rules(paths: &[&str]) -> String {
    use crate::storage::routes::{LOCAL_PATHS_END, LOCAL_PATHS_START, rewrite_managed_path_block};
    rewrite_managed_path_block(
        "*.log\n",
        LOCAL_PATHS_START,
        LOCAL_PATHS_END,
        &paths.iter().map(|path| path.to_string()).collect(),
        false,
    )
}

fn local_rule_paths(root: &Path) -> Vec<String> {
    use crate::storage::routes::{LOCAL_PATHS_END, LOCAL_PATHS_START, parse_managed_paths};
    let contents = fs::read_to_string(root.join(".gitignore")).unwrap_or_default();
    parse_managed_paths(&contents, LOCAL_PATHS_START, LOCAL_PATHS_END)
        .unwrap()
        .into_iter()
        .collect()
}

fn local_attachment_space(root: &Path) {
    relation_target_space(root);
    write_tree(
        root,
        &[
            ("Notes/README.md", "---\ntitle: Notes\n---\n"),
            ("Notes/scan.bin", "scan"),
            ("Notes/Deep/clip.bin", "clip"),
            ("Notes2/README.md", "---\ntitle: Notes2\n---\n"),
            ("Notes2/kept.bin", "kept"),
            ("Decisions/report.pdf", "report"),
            ("Loose.md", "---\ntitle: Loose\n---\n"),
        ],
    );
    fs::write(
        root.join(".gitignore"),
        gitignore_with_local_rules(&[
            "Notes/scan.bin",
            "Notes/Deep/clip.bin",
            "Notes2/kept.bin",
            "Decisions/report.pdf",
        ]),
    )
    .unwrap();
}

#[tokio::test]
async fn deleting_content_drops_the_exact_local_rules_of_its_paths_in_the_same_operation() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    local_attachment_space(root);
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    let sink = GroupSink::default();

    // A folder Page drops the rules of its whole tree and no sibling's.
    super::delete(
        space,
        "Notes/README.md",
        Some(space),
        StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        },
    )
    .await
    .expect("delete the folder Page");
    assert_eq!(
        local_rule_paths(root),
        vec!["Decisions/report.pdf", "Notes2/kept.bin"]
    );
    assert!(
        fs::read_to_string(root.join(".gitignore"))
            .unwrap()
            .starts_with("*.log\n")
    );
    let committed = sink
        .take()
        .into_iter()
        .flat_map(|(_, _, paths)| paths)
        .collect::<Vec<_>>();
    assert_contains_all(&committed, root, &[".gitignore", "Notes"]);

    // A Collection drops the rules of its files.
    super::delete(space, "Decisions/README.md", Some(space), runtime(&state))
        .await
        .expect("delete the Collection");
    assert_eq!(local_rule_paths(root), vec!["Notes2/kept.bin"]);

    // A delete that names no ruled path leaves `.gitignore` alone.
    let before = fs::read_to_string(root.join(".gitignore")).unwrap();
    super::delete(
        space,
        "Loose.md",
        Some(space),
        StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        },
    )
    .await
    .expect("delete the leaf Page");
    assert_eq!(fs::read_to_string(root.join(".gitignore")).unwrap(), before);
    let committed = sink
        .take()
        .into_iter()
        .flat_map(|(_, _, paths)| paths)
        .collect::<Vec<_>>();
    assert!(
        !committed.contains(&root.join(".gitignore")),
        "{committed:?}"
    );

    // The last rule gone takes the block with it, the user line stays.
    super::delete(space, "Notes2/README.md", Some(space), runtime(&state))
        .await
        .expect("delete the last ruled Page");
    assert_eq!(
        fs::read_to_string(root.join(".gitignore")).unwrap(),
        "*.log\n"
    );
}

#[tokio::test]
async fn a_failed_delete_restores_the_exact_local_rules_it_dropped() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    local_attachment_space(root);
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    let sink = GroupSink::default();
    let before = source_snapshot(root);

    crate::page::write::inject_failure(Some("delete_remove"), None);
    let error = super::delete(
        space,
        "Notes/README.md",
        Some(space),
        StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        },
    )
    .await
    .expect_err("injected delete failure");
    crate::page::write::inject_failure(None, None);

    assert!(
        error.to_string().contains("injected delete_remove failure"),
        "{error:?}"
    );
    assert_eq!(source_snapshot(root), before);
    assert!(sink.take().is_empty());
}

#[tokio::test]
async fn a_delete_refused_for_a_malformed_local_rules_block_changes_nothing() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    local_attachment_space(root);
    fs::write(
        root.join(".gitignore"),
        "# svode:assets-local-paths:start\n/Notes/scan.bin\n",
    )
    .unwrap();
    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    let before = source_snapshot(root);

    super::delete(space, "Notes/README.md", Some(space), runtime(&state))
        .await
        .expect_err("malformed block");

    assert_eq!(source_snapshot(root), before);
}

/// DF-380 R2: a folder rename and a Page rename by title into names with
/// spaces rewrite the exact LFS rule of a threshold attachment in the quoted
/// form, so the commit of the operation keeps the file an LFS pointer.
#[tokio::test]
async fn df_380_renames_into_names_with_spaces_keep_a_threshold_attachment_in_lfs() {
    use crate::git::cli::GitCli;
    use crate::page::nonce::WriteNonceRegistry;
    use crate::page::write::{PageWrite, write};
    use crate::storage::policy::check_lfs_filters;
    use crate::storage::routes::{
        LFS_PATHS_END, LFS_PATHS_START, lfs_path_rule, rewrite_managed_path_block,
    };

    let Some(cli) = GitCli::detect().ok().filter(GitCli::lfs_available) else {
        return;
    };
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let git = async |args: &[&str]| {
        let out = cli.exec(root, args).await.unwrap();
        assert_eq!(out.exit_code, 0, "git {args:?}: {}", out.stderr);
        out.stdout
    };
    crate::page::test_support::scaffold_space(root, "Root");
    git(&["init", "-q"]).await;
    git(&["config", "user.email", "test@example.com"]).await;
    git(&["config", "user.name", "Svode Test"]).await;
    git(&["lfs", "install", "--local"]).await;
    let content = "x".repeat(2_000);
    write_tree(
        root,
        &[
            ("Notes/Topic.md", "---\ntitle: Topic\n---\n"),
            ("Notes/big.mov", &content),
            ("Plan/README.md", "---\ntitle: Plan\n---\n"),
            ("Plan/clip.mov", &content),
        ],
    );
    fs::write(
        root.join(".gitattributes"),
        rewrite_managed_path_block(
            "",
            LFS_PATHS_START,
            LFS_PATHS_END,
            &["Notes/big.mov".to_string(), "Plan/clip.mov".to_string()].into(),
            true,
        ),
    )
    .unwrap();
    git(&["add", "-A"]).await;
    git(&["commit", "-q", "-m", "init"]).await;
    let pointer = async |path: &str| git(&["cat-file", "-p", &format!("HEAD:{path}")]).await;
    assert!(
        pointer("Notes/big.mov")
            .await
            .starts_with("version https://git-lfs")
    );

    let space = root.to_str().unwrap();
    let state = IndexRuntimeState::default();
    // The commit takes the paths the operation names that are on disk and
    // the files it moved.
    let relative = |paths: Vec<std::path::PathBuf>, moved: &[&str]| {
        paths
            .into_iter()
            .filter(|path| path.exists())
            .map(|path| {
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .chain(moved.iter().map(|path| path.to_string()))
            .collect::<Vec<_>>()
    };

    // A folder rename.
    let sink = GroupSink::default();
    super::rename(
        space,
        "Notes",
        "My Notes",
        Some(space),
        StructureRuntime {
            commits: Some(&sink),
            ..runtime(&state)
        },
    )
    .await
    .unwrap();
    let committed = relative(
        sink.take()
            .into_iter()
            .flat_map(|(_, _, paths)| paths)
            .collect(),
        &["Notes/Topic.md", "Notes/big.mov"],
    );
    assert!(
        committed.contains(&".gitattributes".to_string()),
        "{committed:?}"
    );
    crate::git::ops::commit_paths(&cli, root, &committed)
        .await
        .unwrap();

    // A Page rename by title.
    let nonces = WriteNonceRegistry::new();
    let authorized = std::sync::Mutex::new(Vec::new());
    let outcome = write(
        PageWrite {
            space,
            path: "Plan/README.md",
            content: "",
            title: Some("My Plan"),
            icon: None,
            extra: None,
            metadata: None,
            field_batch: None,
            skip_rename: false,
            project: Some(space),
            source_version: None,
        },
        crate::page::test_support::runtime(&state, &nonces),
        |paths| {
            authorized.lock().unwrap().extend(paths.clone());
            async move { Ok::<_, crate::page::PageError>(paths) }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.result.new_path.as_deref(),
        Some("My Plan/README.md")
    );
    let committed = relative(
        authorized.into_inner().unwrap(),
        &["Plan/README.md", "Plan/clip.mov", "My Plan"],
    );
    assert!(
        committed.contains(&".gitattributes".to_string()),
        "{committed:?}"
    );
    crate::git::ops::commit_paths(&cli, root, &committed)
        .await
        .unwrap();

    let attributes = fs::read_to_string(root.join(".gitattributes")).unwrap();
    for path in ["My Notes/big.mov", "My Plan/clip.mov"] {
        assert!(attributes.contains(&lfs_path_rule(path)), "{attributes}");
    }
    let checks = check_lfs_filters(
        &cli,
        root,
        &[
            "My Notes/big.mov".to_string(),
            "My Plan/clip.mov".to_string(),
        ],
    )
    .await
    .unwrap();
    assert!(
        checks.iter().all(|check| check.value == "lfs"),
        "{checks:?}"
    );
    for path in ["My Notes/big.mov", "My Plan/clip.mov"] {
        let stored = pointer(path).await;
        assert!(
            stored.starts_with("version https://git-lfs"),
            "{path}: {stored}"
        );
    }
}

#[tokio::test]
async fn move_cover_owner_updates_collection_index_and_rolls_back_as_one_tree() {
    use crate::page::Cover;
    use crate::page::store;
    for failure in [true, false] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let space = root.to_str().unwrap();
        crate::page::test_support::scaffold_space(root, "Root");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("Archive")).unwrap();
        write_tree(
            root,
            &[
                ("Tasks/schema.yaml", "columns: []\n"),
                (
                    "Tasks/README.md",
                    "---\ntitle: Tasks\ncover:\n  type: image\n  path: Tasks/cover.png\n---\n",
                ),
                (
                    "Tasks/Item/README.md",
                    "---\r\ntitle: Item\r\nicon: null\r\ndescription: null\r\ncover:\r\n  type: image\r\n  path: Tasks/Item/photo.png\r\n  position: 75\r\n  future_key: preserve\r\n---\r\n\r\nItem body\r\n",
                ),
                (
                    "Tasks/Legacy.md",
                    "---\ntitle: Legacy\ncover:\n  type: image\n  path: .assets/old.png\n---\n",
                ),
                (
                    "Tasks/Extra.MD",
                    "---\ntitle: Extra\ncover:\n  type: image\n  path: Tasks/cover.png\n---\n",
                ),
                ("Tasks/cover.png", "cover"),
                ("Tasks/Item/photo.png", "image"),
                (".assets/old.png", "legacy"),
            ],
        );
        let state = IndexRuntimeState::default();
        let pool = state
            .get_or_create(&IndexKey::Root(root.to_path_buf()))
            .await
            .unwrap();
        crate::index::reindex::full_reindex(None::<&SystemGitDateExecutor>, &pool, root, &[])
            .await
            .unwrap();
        let before = source_snapshot(root);
        if failure {
            crate::page::write::inject_failure(Some("move_sources"), None);
        }
        let result =
            super::move_page(space, "Tasks", "Archive", Some(space), runtime(&state)).await;
        crate::page::write::inject_failure(None, None);
        if failure {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("injected move_sources failure")
            );
            assert_eq!(source_snapshot(root), before);
            assert!(!root.join("Archive/Tasks").exists());
            continue;
        }
        result.unwrap();
        assert!(!root.join("Tasks").exists());
        for (path, cover) in [
            ("Archive/Tasks/README.md", "Archive/Tasks/cover.png"),
            (
                "Archive/Tasks/Item/README.md",
                "Archive/Tasks/Item/photo.png",
            ),
            ("Archive/Tasks/Legacy.md", ".assets/old.png"),
            ("Archive/Tasks/Extra.MD", "Archive/Tasks/cover.png"),
        ] {
            let page = store::read(space, path).unwrap();
            assert!(
                matches!(page.meta.cover, Some(Cover::Image {path: ref actual,..}) if actual == cover)
            );
            assert!(root.join(cover).is_file());
        }
        let item = store::read(space, "Archive/Tasks/Item/README.md").unwrap();
        assert_eq!(item.body, "\r\nItem body\r\n");
        let source = fs::read_to_string(root.join("Archive/Tasks/Item/README.md")).unwrap();
        assert!(source.contains("icon: null\r\n"));
        assert!(source.contains("description: null\r\n"));
        assert!(source.contains("future_key: preserve\r\n"));

        for reindex in [false, true] {
            if reindex {
                crate::index::reindex::full_reindex(
                    None::<&SystemGitDateExecutor>,
                    &pool,
                    root,
                    &[],
                )
                .await
                .unwrap();
            }
            let cover: String = sqlx::query_scalar("SELECT cover FROM pages WHERE file_path = ?")
                .bind("Archive/Tasks/Item/README.md")
                .fetch_one(&pool)
                .await
                .unwrap();
            let cover: Cover = serde_json::from_str(&cover).unwrap();
            assert!(
                matches!(cover, Cover::Image {path,position:Some(75)} if path == "Archive/Tasks/Item/photo.png")
            );
            assert!(
                !indexed_paths(&pool)
                    .await
                    .contains(&"Tasks/Item/README.md".into())
            );
        }
    }
}

#[tokio::test]
async fn moving_a_plain_tree_rolls_back_uppercase_cover_source_bytes() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    crate::page::test_support::scaffold_space(root, "Root");
    fs::create_dir_all(root.join("Archive")).unwrap();
    write_tree(
        root,
        &[
            (
                "Folder/Sub.MD",
                "---\ntitle: Sub\ncover:\n  type: image\n  path: Folder/photo.png\n---\n",
            ),
            ("Folder/photo.png", "image"),
        ],
    );
    let state = IndexRuntimeState::default();
    let space = root.to_str().unwrap();
    let before = fs::read(root.join("Folder/Sub.MD")).unwrap();
    crate::page::write::inject_failure(Some("move_sources"), None);
    let error = super::move_page(space, "Folder", "Archive", Some(space), runtime(&state))
        .await
        .unwrap_err();
    crate::page::write::inject_failure(None, None);
    assert!(error.to_string().contains("injected move_sources failure"));
    assert_eq!(fs::read(root.join("Folder/Sub.MD")).unwrap(), before);
    assert_eq!(fs::read(root.join("Folder/photo.png")).unwrap(), b"image");
    assert!(!root.join("Archive/Folder").exists());
}
