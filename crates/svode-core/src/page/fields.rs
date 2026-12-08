use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;

use crate::collections::CollectionError;
use crate::collections::engine::{ItemFieldBatchIntent, prepare_item_field_batch};
use crate::page::dates::GitDateExecutor;
use crate::page::store;
use crate::page::{PageError, disk_spelling, ensure_path_in_space};

use super::write::{PageRuntime, PageWrite, PageWriteOutcome};

/// One item-field batch: literal Desktop/MCP values or a Routine batch whose
/// runtime sentinels are resolved while the plan is prepared.
pub struct PageFieldUpdate<'a> {
    pub space: &'a str,
    pub path: &'a str,
    pub project: Option<&'a str>,
    pub values: &'a BTreeMap<String, Value>,
    pub intent: ItemFieldBatchIntent,
}

pub struct PageFieldOutcome {
    /// The source the write addressed, in the disk spelling, before any
    /// rename.
    pub source_path: String,
    pub page: store::Page,
    /// The version derived from the bytes this Page mutation serialized.
    pub written_version: Option<String>,
    pub changed_paths: Vec<PathBuf>,
}

/// Prepare the Collection field plan from the current source and apply it
/// through the Page write owner: one authorization over the full
/// touched-set, one source apply with rollback and one projection
/// publication. A source changed after the plan was read is planned again.
pub async fn update<E, F, Fut, Err>(
    request: PageFieldUpdate<'_>,
    runtime: PageRuntime<'_, E>,
    authorize: F,
) -> Result<PageFieldOutcome, Err>
where
    E: GitDateExecutor,
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, Err>>,
    Err: From<PageError> + crate::git::access::RepositoryAccessRefusal,
{
    let space = request.space;
    let PageWriteOutcome {
        result,
        source_path,
        published_version,
        changed_paths,
        ..
    } = apply_batch(
        request,
        runtime,
        crate::routines::model::CollectionEventOrigin::managed(),
        authorize,
        || std::future::ready(Ok(())),
    )
    .await?;
    let current_path = result.new_path.as_deref().unwrap_or(&source_path);
    let mut page = store::read(space, current_path)?;
    page.warnings = result.warnings;
    Ok(PageFieldOutcome {
        source_path,
        page,
        written_version: published_version,
        changed_paths,
    })
}

/// Apply the already permitted runtime Routine action through the same
/// field batch owner. Source publication and the direct index observation
/// share its exact run origin; no post-write watcher-tagging race. Return
/// the write outcome itself, since an unavailable Page readback after an
/// applied source write must not be mistaken for a failed mutation.
pub async fn update_for_routine<E, F, Fut, C, Check, Err>(
    request: PageFieldUpdate<'_>,
    runtime: PageRuntime<'_, E>,
    run_id: &str,
    authorize: F,
    check_permitted_source: C,
) -> Result<PageWriteOutcome, Err>
where
    E: GitDateExecutor,
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, Err>>,
    C: Fn() -> Check,
    Check: std::future::Future<Output = Result<(), Err>>,
    Err: From<PageError> + crate::git::access::RepositoryAccessRefusal,
{
    if !matches!(request.intent, ItemFieldBatchIntent::Routine) || run_id.is_empty() {
        return Err(Err::from(PageError::General(
            "missing admitted Routine action origin".into(),
        )));
    }
    use crate::routines::model::{CollectionEventOrigin, CollectionEventSourceKind};
    apply_batch(
        request,
        runtime,
        CollectionEventOrigin {
            source_kind: CollectionEventSourceKind::Managed,
            origin: Some("routine_update_properties".into()),
            routine_run_id: Some(run_id.into()),
        },
        authorize,
        check_permitted_source,
    )
    .await
}

async fn apply_batch<E, F, Fut, C, Check, Err>(
    request: PageFieldUpdate<'_>,
    runtime: PageRuntime<'_, E>,
    origin: crate::routines::model::CollectionEventOrigin,
    authorize: F,
    check_permitted_source: C,
) -> Result<PageWriteOutcome, Err>
where
    E: GitDateExecutor,
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, Err>>,
    C: Fn() -> Check,
    Check: std::future::Future<Output = Result<(), Err>>,
    Err: From<PageError> + crate::git::access::RepositoryAccessRefusal,
{
    ensure_path_in_space(request.space, request.path).map_err(Err::from)?;
    let PageFieldUpdate {
        space,
        path,
        project,
        values,
        intent,
    } = request;
    let path: &str = &disk_spelling(space, path);
    if values.is_empty() {
        return Err(Err::from(PageError::from(CollectionError::Schema(
            "property batch cannot be empty".to_string(),
        ))));
    }
    let authorize = &authorize;
    let check_permitted_source = &check_permitted_source;
    let origin = &origin;
    super::write::on_current_source(path, || async move {
        let current = store::read(space, path)?;
        let batch = prepare_item_field_batch(space, project, path, values, intent)
            .map_err(PageError::from)?;
        let has_title = batch.title().is_some();
        super::write::write_with_origin(
            PageWrite {
                space,
                path,
                content: &current.body,
                title: None,
                icon: None,
                extra: None,
                metadata: None,
                field_batch: Some(batch),
                skip_rename: !has_title,
                project,
                source_version: current.source_version.as_ref(),
            },
            runtime,
            origin.clone(),
            |paths| {
                let authorized = authorize(paths);
                async move { authorized.await.map_err(super::write::Attempt::Failed) }
            },
            || {
                let checked = check_permitted_source();
                async move { checked.await.map_err(super::write::Attempt::Failed) }
            },
        )
        .await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::state::IndexRuntimeState;
    use crate::page::nonce::WriteNonceRegistry;
    use crate::page::test_support::runtime;
    use std::fs;
    use std::path::Path;

    async fn update_fields(
        root: &Path,
        path: &str,
        values: BTreeMap<String, Value>,
        intent: ItemFieldBatchIntent,
    ) -> Result<PageFieldOutcome, PageError> {
        update(
            PageFieldUpdate {
                space: root.to_str().unwrap(),
                path,
                project: None,
                values: &values,
                intent,
            },
            runtime(&IndexRuntimeState::default(), &WriteNonceRegistry::new()),
            |mut paths| async move {
                paths.push(root.to_path_buf());
                Ok(paths)
            },
        )
        .await
    }

    async fn save_fields(
        root: &Path,
        path: &str,
        values: BTreeMap<String, Value>,
    ) -> Result<PageFieldOutcome, PageError> {
        update_fields(root, path, values, ItemFieldBatchIntent::Literal).await
    }

    #[tokio::test]
    async fn field_batch_renames_before_final_relation_projection_and_reports_full_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("tasks")).unwrap();
        fs::create_dir_all(root.join("people")).unwrap();
        fs::write(
            root.join("tasks/schema.yaml"),
            "columns:\n  - name: Person\n    type: relation\n    relation: people\n    limit: one\n    two_way: Tasks\n  - { name: note, type: text }\nviews: []\n",
        )
        .unwrap();
        fs::write(
            root.join("people/schema.yaml"),
            "columns:\n  - name: Tasks\n    type: relation\n    relation: tasks\n    two_way: Person\nviews: []\n",
        )
        .unwrap();
        fs::write(
            root.join("tasks/Old.md"),
            "---\ntitle: Old\nnote: before\nobsolete: remove me\n---\nBody\n",
        )
        .unwrap();
        fs::write(root.join("people/Ada.md"), "---\ntitle: Ada\n---\nPerson\n").unwrap();

        let outcome = save_fields(
            root,
            "tasks/Old.md",
            BTreeMap::from([
                ("Person".into(), Value::String("Ada.md".into())),
                ("note".into(), Value::String("{{date}}".into())),
                ("description".into(), Value::String("  ".into())),
                ("id".into(), Value::String("external-id".into())),
                ("obsolete".into(), Value::Null),
                ("unknown".into(), Value::String("kept".into())),
                ("title".into(), Value::String("New".into())),
            ]),
        )
        .await
        .unwrap();

        assert_eq!(outcome.page.path, "tasks/New.md");
        let item = store::read(root.to_str().unwrap(), "tasks/New.md").unwrap();
        assert_eq!(
            item.meta
                .extra
                .get("note")
                .and_then(serde_norway::Value::as_str),
            Some("{{date}}")
        );
        assert_eq!(item.meta.description.as_deref(), Some("  "));
        assert_eq!(
            item.meta
                .extra
                .get("id")
                .and_then(serde_norway::Value::as_str),
            Some("external-id")
        );
        assert!(!item.meta.extra.contains_key("obsolete"));
        assert_eq!(
            item.meta
                .extra
                .get("unknown")
                .and_then(serde_norway::Value::as_str),
            Some("kept")
        );
        let person = store::read(root.to_str().unwrap(), "people/Ada.md").unwrap();
        assert_eq!(
            person
                .meta
                .extra
                .get("Tasks")
                .and_then(serde_norway::Value::as_sequence)
                .and_then(|values| values.first())
                .and_then(serde_norway::Value::as_str),
            Some("New.md")
        );
        for expected in [
            root.join("tasks/Old.md"),
            root.join("tasks/New.md"),
            root.join("people/Ada.md"),
        ] {
            assert!(outcome.changed_paths.contains(&expected), "{expected:?}");
        }
    }

    #[tokio::test]
    async fn field_batch_rejects_read_only_fields_before_valid_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("tasks")).unwrap();
        fs::write(
            root.join("tasks/schema.yaml"),
            "columns:\n  - { name: uid, type: unique_id, prefix: TASK, next: 2 }\n  - { name: note, type: text }\nviews: []\n",
        )
        .unwrap();
        let source = "---\ntitle: Old\nuid: TASK-1\nnote: before\n---\nBody\n";
        fs::write(root.join("tasks/Old.md"), source).unwrap();

        for read_only in ["created", "updated", "uid"] {
            let result = save_fields(
                root,
                "tasks/Old.md",
                BTreeMap::from([
                    ("note".into(), Value::String("after".into())),
                    (read_only.into(), Value::Null),
                ]),
            )
            .await;
            assert!(result.is_err(), "{read_only}");
            assert_eq!(
                fs::read_to_string(root.join("tasks/Old.md")).unwrap(),
                source,
                "{read_only}"
            );
        }
    }

    #[tokio::test]
    async fn field_batch_prevalidates_all_values_before_title_or_custom_write() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("tasks")).unwrap();
        fs::write(
            root.join("tasks/schema.yaml"),
            "columns:\n  - { name: count, type: number }\nviews: []\n",
        )
        .unwrap();
        let source = "---\ntitle: Old\ncount: 1\n---\nBody\n";
        fs::write(root.join("tasks/Old.md"), source).unwrap();

        let result = save_fields(
            root,
            "tasks/Old.md",
            BTreeMap::from([
                ("description".into(), Value::String("x".repeat(501))),
                ("count".into(), Value::Number(2.into())),
                ("title".into(), Value::String("New".into())),
            ]),
        )
        .await;
        let error = result.err().expect("invalid batch must fail");

        assert!(error.to_string().contains("description"));
        assert_eq!(
            fs::read_to_string(root.join("tasks/Old.md")).unwrap(),
            source
        );
        assert!(!root.join("tasks/New.md").exists());
    }

    #[tokio::test]
    async fn a_field_batch_keeps_a_change_made_after_its_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("tasks")).unwrap();
        fs::write(
            root.join("tasks/schema.yaml"),
            "columns:\n  - { name: Status, type: text }\n  - { name: note, type: text }\nviews: []\n",
        )
        .unwrap();
        fs::write(
            root.join("tasks/item.md"),
            "---\ntitle: Item\nStatus: Todo\nnote: first\n---\nBody\n",
        )
        .unwrap();
        let values = BTreeMap::from([("Status".into(), Value::String("Done".into()))]);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let outcome = update(
            PageFieldUpdate {
                space: root.to_str().unwrap(),
                path: "tasks/item.md",
                project: None,
                values: &values,
                intent: ItemFieldBatchIntent::Literal,
            },
            runtime(&IndexRuntimeState::default(), &WriteNonceRegistry::new()),
            |mut paths| {
                // Another writer changes another field and the body after
                // the batch read the item and before its write guard.
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    fs::write(
                        root.join("tasks/item.md"),
                        "---\ntitle: Item\nStatus: Todo\nnote: second\n---\nOther body\n",
                    )
                    .unwrap();
                }
                async move {
                    paths.push(root.to_path_buf());
                    Ok::<_, PageError>(paths)
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let item = store::read(root.to_str().unwrap(), "tasks/item.md").unwrap();
        assert_eq!(item.body, "Other body\n");
        assert_eq!(
            item.meta
                .extra
                .get("note")
                .and_then(serde_norway::Value::as_str),
            Some("second")
        );
        assert_eq!(
            item.meta
                .extra
                .get("Status")
                .and_then(serde_norway::Value::as_str),
            Some("Done")
        );
        assert_eq!(outcome.page.body, "Other body\n");
    }

    #[tokio::test]
    async fn empty_batch_is_rejected_before_any_plan() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("tasks")).unwrap();
        fs::write(root.join("tasks/item.md"), "---\ntitle: Item\n---\nBody\n").unwrap();

        let error = save_fields(root, "tasks/item.md", BTreeMap::new())
            .await
            .err()
            .expect("empty batch must fail");

        assert!(
            error.to_string().contains("property batch cannot be empty"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn routine_property_batch_applies_multiple_values_null_and_date_sentinel() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("tasks")).unwrap();
        fs::write(
            root.join("tasks/schema.yaml"),
            "columns:\n  - { name: completed_at, type: date }\n  - { name: note, type: text }\n  - { name: reviewed, type: boolean }\nviews: []\n",
        )
        .unwrap();
        fs::write(
            root.join("tasks/item.md"),
            "---\ntitle: Item\nnote: old\nreviewed: false\n---\nBody\n",
        )
        .unwrap();

        let outcome = update_fields(
            root,
            "tasks/item.md",
            BTreeMap::from([
                ("completed_at".into(), Value::String("{{date}}".into())),
                ("note".into(), Value::Null),
                ("reviewed".into(), Value::Bool(true)),
            ]),
            ItemFieldBatchIntent::Routine,
        )
        .await
        .unwrap();

        let updated = outcome.page;
        let completed_at = updated
            .meta
            .extra
            .get("completed_at")
            .and_then(serde_norway::Value::as_str)
            .unwrap();
        assert_eq!(completed_at.len(), 10);
        assert_eq!(completed_at.as_bytes()[4], b'-');
        assert_eq!(completed_at.as_bytes()[7], b'-');
        assert!(!updated.meta.extra.contains_key("note"));
        assert_eq!(
            updated.meta.extra.get("reviewed"),
            Some(&serde_norway::Value::Bool(true))
        );
        assert_eq!(updated.body, "Body\n");
    }

    #[tokio::test]
    async fn routine_property_final_source_check_refuses_without_effect_or_nonce() {
        use std::cell::Cell;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("tasks")).unwrap();
        fs::write(
            root.join("tasks/schema.yaml"),
            "columns:\n  - { name: note, type: text }\nviews: []\n",
        )
        .unwrap();
        let path = root.join("tasks/item.md");
        let before = "---\ntitle: Item\nnote: old\n---\nBody\n";
        fs::write(&path, before).unwrap();
        let nonces = WriteNonceRegistry::new();
        let index = IndexRuntimeState::default();
        let authorized = Cell::new(false);
        let checked = Cell::new(false);
        let result = update_for_routine(
            PageFieldUpdate {
                space: root.to_str().unwrap(),
                path: "tasks/item.md",
                project: None,
                values: &BTreeMap::from([("note".into(), Value::String("changed".into()))]),
                intent: ItemFieldBatchIntent::Routine,
            },
            runtime(&index, &nonces),
            "permitted-test",
            |paths| {
                authorized.set(true);
                std::future::ready(Ok::<_, PageError>(paths))
            },
            || {
                assert!(authorized.get());
                checked.set(true);
                std::future::ready(Err(PageError::General("original action changed".into())))
            },
        )
        .await;
        assert!(
            matches!(result, Err(PageError::General(detail)) if detail == "original action changed")
        );
        assert!(checked.get());
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert!(
            nonces
                .take_metadata(&path.canonicalize().unwrap())
                .is_none()
        );
    }

    #[tokio::test]
    async fn routine_property_batch_rejects_system_fields_and_keeps_sources() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("tasks")).unwrap();
        fs::write(
            root.join("tasks/schema.yaml"),
            "columns:\n  - { name: note, type: text }\nviews: []\n",
        )
        .unwrap();
        let source = "---\ntitle: Item\nnote: old\n---\nBody\n";
        fs::write(root.join("tasks/item.md"), source).unwrap();

        let error = update_fields(
            root,
            "tasks/item.md",
            BTreeMap::from([
                ("note".into(), Value::String("after".into())),
                ("title".into(), Value::String("Renamed".into())),
            ]),
            ItemFieldBatchIntent::Routine,
        )
        .await
        .err()
        .expect("system field must be rejected");

        assert!(
            error.to_string().contains("system field 'title'"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(root.join("tasks/item.md")).unwrap(),
            source
        );
    }

    #[tokio::test]
    async fn routine_property_batch_rolls_back_source_and_reverse_relation_on_late_failure() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("tasks")).unwrap();
        fs::create_dir_all(root.join("people")).unwrap();
        fs::write(
            root.join("tasks/schema.yaml"),
            "columns:\n  - name: A_Link\n    type: relation\n    relation: people\n    limit: one\n    two_way: Tasks\n  - { name: Z_Count, type: number }\nviews: []\n",
        )
        .unwrap();
        fs::write(
            root.join("people/schema.yaml"),
            "columns:\n  - name: Tasks\n    type: relation\n    relation: tasks\n    two_way: A_Link\nviews: []\n",
        )
        .unwrap();
        let source_path = root.join("tasks/item.md");
        let target_path = root.join("people/person.md");
        fs::write(&source_path, "---\ntitle: Item\nZ_Count: 1\n---\nTask\n").unwrap();
        fs::write(&target_path, "---\ntitle: Person\n---\nPerson\n").unwrap();
        let source_before = fs::read(&source_path).unwrap();
        let target_before = fs::read(&target_path).unwrap();

        let error = update_fields(
            root,
            "tasks/item.md",
            BTreeMap::from([
                ("A_Link".into(), Value::String("person.md".into())),
                ("Z_Count".into(), Value::String("not-a-number".into())),
            ]),
            ItemFieldBatchIntent::Routine,
        )
        .await
        .err()
        .expect("invalid value must fail");

        assert!(error.to_string().contains("Z_Count"));
        assert_eq!(fs::read(&source_path).unwrap(), source_before);
        assert_eq!(fs::read(&target_path).unwrap(), target_before);
    }

    #[tokio::test]
    async fn property_action_origin_keeps_inverse_watcher_behind_publication_and_rolls_back() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("tasks")).unwrap();
        fs::create_dir_all(root.join("people")).unwrap();
        fs::write(root.join("tasks/schema.yaml"),
            "columns:\n  - name: Person\n    type: relation\n    relation: people\n    limit: one\n    two_way: Tasks\n  - { name: reviewed, type: boolean }\nviews: []\n").unwrap();
        fs::write(root.join("people/schema.yaml"),
            "columns:\n  - name: Tasks\n    type: relation\n    relation: tasks\n    two_way: Person\nviews: []\n").unwrap();
        let item = root.join("tasks/Item.md");
        let inverse = root.join("people/Person.md");
        let before = b"---\ntitle: Item\nreviewed: false\n---\nBody\n";
        let other_before = b"---\ntitle: Person\n---\nPerson\n";
        fs::write(&item, before).unwrap();
        fs::write(&inverse, other_before).unwrap();
        let values = BTreeMap::from([
            ("Person".into(), Value::String("Person.md".into())),
            ("reviewed".into(), Value::Bool(true)),
        ]);
        let state = IndexRuntimeState::default();
        let nonces = std::sync::Arc::new(WriteNonceRegistry::new());
        let request = || PageFieldUpdate {
            space: root.to_str().unwrap(),
            path: "tasks/Item.md",
            project: None,
            values: &values,
            intent: ItemFieldBatchIntent::Routine,
        };
        // A fault after the actual inverse relation write must restore both
        // sources and publish neither managed origin nor watcher nonce.
        super::super::write::inject_failure(Some("order"), None);
        let failed = update_for_routine(
            request(),
            runtime(&state, &nonces),
            "run",
            |paths| async move { Ok::<_, PageError>(paths) },
            || std::future::ready(Ok(())),
        )
        .await;
        super::super::write::inject_failure(None, None);
        assert!(failed.is_err());
        assert_eq!(fs::read(&item).unwrap(), before);
        assert_eq!(fs::read(&inverse).unwrap(), other_before);
        assert!(
            nonces
                .take_metadata(&item.canonicalize().unwrap())
                .is_none()
        );

        let (start_tx, start_rx) = std::sync::mpsc::channel();
        let (attempt_tx, attempt_rx) = std::sync::mpsc::channel();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let acquired_rx = std::sync::Arc::new(std::sync::Mutex::new(acquired_rx));
        let watcher = std::thread::spawn({
            let nonces = nonces.clone();
            move || {
                start_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                attempt_tx.send(()).unwrap();
                nonces
                    .with_source_publication(|| {
                        acquired_tx.send(()).unwrap();
                        Ok(())
                    })
                    .unwrap();
            }
        });
        // At this existing checkpoint the source phase is already over,
        // and Git's repository write guard has been released.
        super::super::write::inject_effect(
            "projection",
            Box::new({
                let acquired_rx = acquired_rx.clone();
                move || {
                    start_tx.send(()).unwrap();
                    attempt_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap();
                    assert!(
                        acquired_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(std::time::Duration::from_millis(50))
                            .is_err(),
                        "watcher must wait until direct Routine publication"
                    );
                }
            }),
        );
        let completed = update_for_routine(
            request(),
            runtime(&state, &nonces),
            "run",
            |paths| async move { Ok::<_, PageError>(paths) },
            || std::future::ready(Ok(())),
        )
        .await
        .unwrap();
        acquired_rx
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        watcher.join().unwrap();
        assert!(completed.changed_paths.contains(&inverse));
        let metadata = nonces.take_metadata(&item.canonicalize().unwrap()).unwrap();
        assert_eq!(metadata.origin, "routine_update_properties");
        assert_eq!(metadata.routine_run_id.as_deref(), Some("run"));
        let inverse_metadata = nonces
            .take_metadata(&inverse.canonicalize().unwrap())
            .unwrap();
        assert_eq!(inverse_metadata.origin, "routine_update_properties");
        assert_eq!(inverse_metadata.routine_run_id.as_deref(), Some("run"));
        assert_ne!(inverse_metadata.nonce, metadata.nonce);

        // Direct projection is a derived operation, not part of rollback.
        // Even when it fails, the exact actual inverse serialization is
        // available to a bounded watcher echo, but a later external edit
        // is not mislabeled as this write.
        let cleared = BTreeMap::from([("Person".into(), Value::Null)]);
        super::super::write::inject_failure(Some("projection"), None);
        let projected = update_for_routine(
            PageFieldUpdate {
                values: &cleared,
                ..request()
            },
            runtime(&state, &nonces),
            "run-second",
            |paths| async move { Ok::<_, PageError>(paths) },
            || std::future::ready(Ok(())),
        )
        .await
        .unwrap();
        super::super::write::inject_failure(None, None);
        assert!(
            projected
                .result
                .warnings
                .iter()
                .any(|w| w.kind == "projection_update_failed")
        );
        let inverse_metadata = nonces
            .take_metadata(&inverse.canonicalize().unwrap())
            .unwrap();
        assert_eq!(
            inverse_metadata.routine_run_id.as_deref(),
            Some("run-second")
        );
        fs::write(&item, "externally replaced").unwrap();
        assert!(
            nonces
                .take_metadata(&item.canonicalize().unwrap())
                .is_none()
        );
    }
}
