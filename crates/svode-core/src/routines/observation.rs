use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::model::{
    CollectionEvent, CollectionEventOrigin, EventMatch, RoutineItem, RoutineTrigger,
};
use sqlx::{Row, Sqlite, SqlitePool, Transaction};

use crate::collections::model::CollectionSchema;
use crate::index::model::IndexedPage;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedItemSnapshot {
    pub repository_path: String,
    pub collection_path: String,
    #[serde(rename = "entryPath")]
    pub item_path: String,
    pub title: String,
    pub fields: BTreeMap<String, Value>,
    pub created: String,
    pub updated: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ObservationError {
    #[error("Database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("Serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

pub fn snapshot_from_item(
    repository_path: &Path,
    item: &IndexedPage,
) -> Result<Option<IndexedItemSnapshot>, ObservationError> {
    let Some(collection_path) = item.collection_root_path.as_deref() else {
        return Ok(None);
    };
    Ok(Some(IndexedItemSnapshot {
        repository_path: repository_path.to_string_lossy().to_string(),
        collection_path: collection_path.to_string(),
        item_path: item.rel_path.clone(),
        title: item.title.clone(),
        fields: serde_json::from_str(&item.fields_json)?,
        created: item.created.clone(),
        updated: item.updated.clone(),
    }))
}

pub fn snapshot_from_row(
    row: sqlx::sqlite::SqliteRow,
    repository_path: &Path,
) -> Result<IndexedItemSnapshot, ObservationError> {
    let fields_json: String = row.try_get("fields")?;
    Ok(IndexedItemSnapshot {
        repository_path: repository_path.to_string_lossy().to_string(),
        collection_path: row.try_get("collection_root_path")?,
        item_path: row.try_get("file_path")?,
        title: row.try_get("title")?,
        fields: serde_json::from_str(&fields_json)?,
        created: row.try_get("created")?,
        updated: row.try_get("updated")?,
    })
}

pub async fn reconcile_projection_from_index(
    routines_pool: &SqlitePool,
    index_pool: &SqlitePool,
    space_dir: &Path,
) -> Result<(), ObservationError> {
    reconcile_projection_from_index_checked(routines_pool, index_pool, space_dir, || {
        Box::pin(async { Ok::<(), ObservationError>(()) })
    })
    .await
}

pub(crate) async fn reconcile_projection_from_index_checked<
    'a,
    E: From<ObservationError> + Send,
>(
    routines_pool: &SqlitePool,
    index_pool: &SqlitePool,
    space_dir: &Path,
    recheck: impl Fn()
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), E>> + Send + 'a>>
    + Send
    + Sync,
) -> Result<(), E> {
    recheck().await?;
    let rows = sqlx::query(
        "SELECT file_path, title, collection_root_path, fields, created, updated \
         FROM pages WHERE in_collection = 1 AND is_item_head = 1 ORDER BY file_path",
    )
    .fetch_all(index_pool)
    .await
    .map_err(ObservationError::from)?;
    let snapshots = rows
        .into_iter()
        .map(|row| snapshot_from_row(row, space_dir))
        .collect::<Result<Vec<_>, _>>()?;
    let owner_paths = sqlx::query_scalar::<_, String>(
        "SELECT source_path FROM knowledge_source_manifest \
         WHERE source_kind = 'collection_schema' AND diagnostic_code IS NULL \
         ORDER BY source_path",
    )
    .fetch_all(index_pool)
    .await
    .map_err(ObservationError::from)?
    .into_iter()
    .filter_map(|schema_path| {
        if schema_path == "schema.yaml" {
            Some(".".to_string())
        } else {
            schema_path
                .strip_suffix("/schema.yaml")
                .map(ToString::to_string)
        }
    })
    .collect::<BTreeSet<_>>();
    let observed_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);

    recheck().await?;
    let mut transaction = routines_pool
        .begin()
        .await
        .map_err(ObservationError::from)?;
    recheck().await?;
    sqlx::query("DELETE FROM routine_owner_roots")
        .execute(&mut *transaction)
        .await
        .map_err(ObservationError::from)?;
    for owner_path in owner_paths {
        sqlx::query("INSERT INTO routine_owner_roots (owner_path) VALUES (?)")
            .bind(owner_path)
            .execute(&mut *transaction)
            .await
            .map_err(ObservationError::from)?;
    }
    sqlx::query("DELETE FROM routine_observation_baseline")
        .execute(&mut *transaction)
        .await
        .map_err(ObservationError::from)?;
    for snapshot in snapshots {
        sqlx::query(
            "INSERT INTO routine_observation_baseline (entry_path, snapshot_json, observed_at) VALUES (?, ?, ?)",
        )
        .bind(&snapshot.item_path)
        .bind(serde_json::to_string(&snapshot).map_err(ObservationError::from)?)
        .bind(&observed_at)
        .execute(&mut *transaction)
        .await
        .map_err(ObservationError::from)?;
    }
    recheck().await?;
    transaction.commit().await.map_err(ObservationError::from)?;
    recheck().await?;
    Ok(())
}

pub async fn read_snapshot(
    transaction: &mut Transaction<'_, Sqlite>,
    item_path: &str,
) -> Result<Option<IndexedItemSnapshot>, ObservationError> {
    let raw = sqlx::query_scalar::<_, String>(
        "SELECT snapshot_json FROM routine_observation_baseline WHERE entry_path = ?",
    )
    .bind(item_path)
    .fetch_optional(&mut **transaction)
    .await?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(ObservationError::from))
        .transpose()
}

pub async fn write_snapshot(
    transaction: &mut Transaction<'_, Sqlite>,
    item_path: &str,
    current: Option<&IndexedItemSnapshot>,
) -> Result<(), ObservationError> {
    match current {
        Some(current) => {
            sqlx::query(
                r#"INSERT INTO routine_observation_baseline (entry_path, snapshot_json, observed_at)
                   VALUES (?, ?, ?)
                   ON CONFLICT(entry_path) DO UPDATE SET
                       snapshot_json = excluded.snapshot_json,
                       observed_at = excluded.observed_at"#,
            )
            .bind(item_path)
            .bind(serde_json::to_string(current)?)
            .bind(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true))
            .execute(&mut **transaction)
            .await?;
        }
        None => {
            sqlx::query("DELETE FROM routine_observation_baseline WHERE entry_path = ?")
                .bind(item_path)
                .execute(&mut **transaction)
                .await?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionEventPayload {
    pub repository_path: String,
    pub collection_path: String,
    #[serde(rename = "entryPath")]
    pub item_path: String,
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub property_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "oldEntry")]
    pub old_item: Option<IndexedItemSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "newEntry")]
    pub new_item: Option<IndexedItemSnapshot>,
    pub observed_at: String,
    pub source_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routine_run_id: Option<String>,
    #[serde(default)]
    pub lineage_depth: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_run_id: Option<String>,
}

pub async fn queue_collection_events(
    transaction: &mut Transaction<'_, Sqlite>,
    space_dir: &Path,
    previous: Option<&IndexedItemSnapshot>,
    current: Option<&IndexedItemSnapshot>,
    current_frontmatter_diff_safe: bool,
    origin: &CollectionEventOrigin,
) -> Result<usize, ObservationError> {
    let collection_path = current
        .map(|item| item.collection_path.as_str())
        .or_else(|| previous.map(|item| item.collection_path.as_str()));
    let Some(collection_path) = collection_path else {
        return Ok(0);
    };
    if previous.is_some_and(|item| item.collection_path != collection_path)
        || current.is_some_and(|item| item.collection_path != collection_path)
    {
        return Ok(0);
    }
    let schema_path = if collection_path == "." {
        space_dir.join("schema.yaml")
    } else {
        space_dir.join(collection_path).join("schema.yaml")
    };
    let schema_raw = match fs::read_to_string(&schema_path) {
        Ok(raw) => raw,
        Err(error) => {
            tracing::warn!(
                "collection event skipped; cannot read {}: {error}",
                schema_path.display()
            );
            return Ok(0);
        }
    };
    let schema: CollectionSchema = match serde_norway::from_str(&schema_raw) {
        Ok(schema) => schema,
        Err(error) => {
            tracing::warn!(
                "collection event skipped; malformed schema {}: {error}",
                schema_path.display()
            );
            return Ok(0);
        }
    };
    let columns = schema
        .columns
        .into_iter()
        .map(|column| column.name)
        .collect::<Vec<_>>();
    queue_collection_events_with_columns(
        transaction,
        &columns,
        previous,
        current,
        current_frontmatter_diff_safe,
        origin,
    )
    .await
}

async fn queue_collection_events_with_columns(
    transaction: &mut Transaction<'_, Sqlite>,
    column_names: &[String],
    previous: Option<&IndexedItemSnapshot>,
    current: Option<&IndexedItemSnapshot>,
    current_frontmatter_diff_safe: bool,
    origin: &CollectionEventOrigin,
) -> Result<usize, ObservationError> {
    let collection_path = current
        .map(|item| item.collection_path.as_str())
        .or_else(|| previous.map(|item| item.collection_path.as_str()));
    let Some(collection_path) = collection_path else {
        return Ok(0);
    };
    if previous.is_some_and(|item| item.collection_path != collection_path)
        || current.is_some_and(|item| item.collection_path != collection_path)
    {
        return Ok(0);
    }

    let changes = derive_changes(
        previous,
        current,
        current_frontmatter_diff_safe,
        column_names,
    );
    if changes.is_empty() {
        return Ok(0);
    }

    let routines = event_routines(transaction, collection_path).await?;
    let parent = parent_execution(transaction, origin.routine_run_id.as_deref()).await?;
    if parent.as_ref().is_some_and(|(_, depth)| *depth >= 3) {
        return Ok(0);
    }
    let lineage_depth = parent.as_ref().map_or(0, |(_, depth)| depth + 1);
    let observed_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut inserted = 0;
    for change in &changes {
        for routine in &routines {
            let Some(routine_id) = routine.routine_id.as_deref() else {
                continue;
            };
            if !routine.diagnostics.is_empty() {
                continue;
            }
            let Some(definition) = routine.definition.as_ref() else {
                continue;
            };
            let RoutineTrigger::Event { event, match_ } = &definition.trigger else {
                continue;
            };
            if definition.enabled != Some(true) || !change.matches(*event, match_.as_ref()) {
                continue;
            }
            let item = current.or(previous).expect("change always has an item");
            if !lineage_allows(parent.as_ref(), routine_id) {
                continue;
            }
            let already_active: bool = sqlx::query_scalar(
                r#"SELECT EXISTS(
                     SELECT 1 FROM routine_event_queue queued
                     WHERE queued.owner_path = ? AND queued.routine_id = ?
                       AND queued.entry_path = ? AND queued.state = 'active'
                     UNION ALL
                     SELECT 1
                     FROM routine_runs run
                     JOIN routine_event_queue source
                       ON json_extract(source.payload_json, '$.executionRunId') = run.routine_run_id
                     WHERE run.owner_path = ? AND run.routine_id = ?
                       AND source.entry_path = ? AND run.trigger_type = 'event'
                       AND run.launch_transport = 'acp'
                       AND run.terminal_status IS NULL
                       AND (run.session_status IS NULL OR run.session_status IN ('active', 'unknown'))
                   )"#,
            )
            .bind(collection_path)
            .bind(routine_id)
            .bind(&item.item_path)
            .bind(collection_path)
            .bind(routine_id)
            .bind(&item.item_path)
            .fetch_one(&mut **transaction)
            .await?;
            if already_active {
                continue;
            }
            let event_key = stable_key(&change.key_material(previous, current));
            let queue_key = stable_key(&format!(
                "event-queue\0{}\0{}\0{}\0{}",
                collection_path, routine_id, routine.execution_fingerprint, event_key
            ));
            let payload = CollectionEventPayload {
                repository_path: item.repository_path.clone(),
                collection_path: collection_path.to_string(),
                item_path: item.item_path.clone(),
                event_type: change.event.as_str().to_string(),
                property_key: change.property_key.clone(),
                old_value: change.old_value.clone(),
                new_value: change.new_value.clone(),
                old_item: previous.cloned(),
                new_item: current.cloned(),
                observed_at: observed_at.clone(),
                source_kind: origin.source_kind.as_str().to_string(),
                origin: origin.origin.clone(),
                routine_run_id: origin.routine_run_id.clone(),
                lineage_depth,
                execution_run_id: None,
            };
            let result = sqlx::query(
                r#"INSERT OR IGNORE INTO routine_event_queue (
                    queue_key, event_key, owner_path, routine_id, definition_fingerprint,
                    event_type, entry_path, property_key, payload_json, observed_at, state
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending')"#,
            )
            .bind(&queue_key)
            .bind(&event_key)
            .bind(collection_path)
            .bind(routine_id)
            .bind(&routine.execution_fingerprint)
            .bind(change.event.as_str())
            .bind(&item.item_path)
            .bind(change.property_key.as_deref())
            .bind(serde_json::to_string(&payload)?)
            .bind(&observed_at)
            .execute(&mut **transaction)
            .await?;
            inserted += result.rows_affected() as usize;
        }
    }
    Ok(inserted)
}

fn lineage_allows(parent: Option<&(String, u8)>, routine_id: &str) -> bool {
    parent.is_none_or(|(parent_routine_id, depth)| parent_routine_id != routine_id && *depth < 3)
}

async fn parent_execution(
    transaction: &mut Transaction<'_, Sqlite>,
    routine_run_id: Option<&str>,
) -> Result<Option<(String, u8)>, ObservationError> {
    let Some(routine_run_id) = routine_run_id else {
        return Ok(None);
    };
    let row = sqlx::query(
        "SELECT routine_id, payload_json FROM routine_event_queue WHERE json_extract(payload_json, '$.executionRunId') = ? ORDER BY observed_at DESC LIMIT 1",
    )
    .bind(routine_run_id)
    .fetch_optional(&mut **transaction)
    .await?;
    row.map(|row| {
        let payload: CollectionEventPayload =
            serde_json::from_str(&row.try_get::<String, _>("payload_json")?)?;
        Ok((row.try_get("routine_id")?, payload.lineage_depth))
    })
    .transpose()
}

async fn event_routines(
    transaction: &mut Transaction<'_, Sqlite>,
    owner_path: &str,
) -> Result<Vec<RoutineItem>, ObservationError> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT row_json FROM routine_definitions WHERE owner_path = ? ORDER BY routine_id",
    )
    .bind(owner_path)
    .fetch_all(&mut **transaction)
    .await?;
    rows.into_iter()
        .filter_map(|raw| match serde_json::from_str(&raw) {
            Ok(row) => Some(Ok(row)),
            Err(error) => {
                tracing::warn!("invalid cached routine row for {owner_path}: {error}");
                None
            }
        })
        .collect()
}

#[derive(Debug)]
struct ItemChange {
    event: CollectionEvent,
    property_key: Option<String>,
    old_value: Option<Value>,
    new_value: Option<Value>,
}

impl ItemChange {
    fn matches(&self, event: CollectionEvent, matcher: Option<&EventMatch>) -> bool {
        if self.event != event {
            return false;
        }
        match event {
            CollectionEvent::FieldChanged => matcher.is_some_and(|matcher| {
                self.property_key.as_deref() == Some(matcher.field.as_str())
                    && matcher
                        .from
                        .as_ref()
                        .is_none_or(|value| self.old_value.as_ref() == Some(value))
                    && matcher
                        .to
                        .as_ref()
                        .is_none_or(|value| self.new_value.as_ref() == Some(value))
            }),
            _ => matcher.is_none(),
        }
    }

    fn key_material(
        &self,
        previous: Option<&IndexedItemSnapshot>,
        current: Option<&IndexedItemSnapshot>,
    ) -> String {
        let item = current.or(previous).expect("change always has an item");
        let material = match self.event {
            CollectionEvent::FieldChanged => serde_json::json!({
                "eventType": self.event.as_str(),
                "collectionPath": item.collection_path,
                "entryPath": item.item_path,
                "propertyKey": self.property_key,
                "oldValue": self.old_value,
                "newValue": self.new_value,
            }),
            CollectionEvent::ItemCreated => serde_json::json!({
                "eventType": self.event.as_str(),
                "entry": current.map(portable_snapshot_key),
            }),
            CollectionEvent::ItemDeleted => serde_json::json!({
                "eventType": self.event.as_str(),
                "entry": previous.map(portable_snapshot_key),
            }),
        };
        serde_json::to_string(&material).expect("event key material is serializable")
    }
}

fn portable_snapshot_key(item: &IndexedItemSnapshot) -> Value {
    serde_json::json!({
        "collectionPath": item.collection_path,
        "entryPath": item.item_path,
        "title": item.title,
        "fields": item.fields,
    })
}

fn derive_changes(
    previous: Option<&IndexedItemSnapshot>,
    current: Option<&IndexedItemSnapshot>,
    current_frontmatter_diff_safe: bool,
    column_names: &[String],
) -> Vec<ItemChange> {
    match (previous, current) {
        (None, Some(_)) if current_frontmatter_diff_safe => vec![ItemChange {
            event: CollectionEvent::ItemCreated,
            property_key: None,
            old_value: None,
            new_value: None,
        }],
        (Some(_), None) => vec![ItemChange {
            event: CollectionEvent::ItemDeleted,
            property_key: None,
            old_value: None,
            new_value: None,
        }],
        (Some(old), Some(new)) if current_frontmatter_diff_safe => {
            let keys = column_names.iter().cloned().collect::<BTreeSet<String>>();
            keys.into_iter()
                .filter_map(|key| {
                    let old_value = old.fields.get(&key).cloned().unwrap_or(Value::Null);
                    let new_value = new.fields.get(&key).cloned().unwrap_or(Value::Null);
                    (old_value != new_value).then_some(ItemChange {
                        event: CollectionEvent::FieldChanged,
                        property_key: Some(key),
                        old_value: Some(old_value),
                        new_value: Some(new_value),
                    })
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

fn stable_key(material: &str) -> String {
    fn fnv(bytes: &[u8], seed: u64) -> u64 {
        bytes.iter().fold(seed, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        })
    }
    format!(
        "{:016x}{:016x}",
        fnv(material.as_bytes(), 0xcbf29ce484222325),
        fnv(material.as_bytes(), 0x84222325cbf29ce4)
    )
}

#[cfg(test)]
mod event_tests {
    use super::*;

    fn snapshot(repository_path: &str) -> IndexedItemSnapshot {
        IndexedItemSnapshot {
            repository_path: repository_path.to_string(),
            collection_path: "tasks".to_string(),
            item_path: "tasks/item.md".to_string(),
            title: "Item".to_string(),
            fields: BTreeMap::from([("Status".to_string(), Value::String("Done".to_string()))]),
            created: "2026-08-08T00:00:00Z".to_string(),
            updated: "2026-08-08T00:01:00Z".to_string(),
        }
    }

    /// Event keys and queued payloads of the build before the item
    /// rename: the key material keeps its stored keys, so the keys
    /// of the same snapshots stay the same, and a queued payload with
    /// the stored payload keys reads and writes back as is.
    #[test]
    fn stored_names_keep_event_keys_and_queued_payloads() {
        let item = snapshot("/repo");
        let field = ItemChange {
            event: CollectionEvent::FieldChanged,
            property_key: Some("Status".to_string()),
            old_value: Some(Value::String("Open".to_string())),
            new_value: Some(Value::String("Done".to_string())),
        };
        let created = ItemChange {
            event: CollectionEvent::ItemCreated,
            property_key: None,
            old_value: None,
            new_value: None,
        };
        let deleted = ItemChange {
            event: CollectionEvent::ItemDeleted,
            property_key: None,
            old_value: None,
            new_value: None,
        };
        for (change, previous, current, material, key) in [
            (
                &created,
                None,
                Some(&item),
                r#"{"entry":{"collectionPath":"tasks","entryPath":"tasks/item.md","fields":{"Status":"Done"},"title":"Item"},"eventType":"collection.entry_created"}"#,
                "52302e2b78f0173104a61817e5d29e32",
            ),
            (
                &deleted,
                Some(&item),
                None,
                r#"{"entry":{"collectionPath":"tasks","entryPath":"tasks/item.md","fields":{"Status":"Done"},"title":"Item"},"eventType":"collection.entry_deleted"}"#,
                "ca1610ac94b9f790ae5a70b505ebd21f",
            ),
            (
                &field,
                Some(&item),
                Some(&item),
                r#"{"collectionPath":"tasks","entryPath":"tasks/item.md","eventType":"collection.field_changed","newValue":"Done","oldValue":"Open","propertyKey":"Status"}"#,
                "16952219bcecaacc245bff3e245e2dfd",
            ),
        ] {
            assert_eq!(change.key_material(previous, current), material);
            assert_eq!(stable_key(material), key);
        }

        for stored in [
            r#"{"repositoryPath":"/repo","collectionPath":"tasks","entryPath":"tasks/item.md","eventType":"collection.field_changed","propertyKey":"Status","oldValue":"Open","newValue":"Done","oldEntry":{"repositoryPath":"/repo","collectionPath":"tasks","entryPath":"tasks/item.md","title":"Item","fields":{"Status":"Done"},"created":"2026-08-08T00:00:00Z","updated":"2026-08-08T00:01:00Z"},"newEntry":{"repositoryPath":"/repo","collectionPath":"tasks","entryPath":"tasks/item.md","title":"Item","fields":{"Status":"Done"},"created":"2026-08-08T00:00:00Z","updated":"2026-08-08T00:01:00Z"},"observedAt":"2026-08-08T00:02:00Z","sourceKind":"watcher","origin":"external","lineageDepth":0}"#,
            r#"{"repositoryPath":"/repo","collectionPath":"tasks","entryPath":"tasks/item.md","eventType":"collection.entry_deleted","oldEntry":{"repositoryPath":"/repo","collectionPath":"tasks","entryPath":"tasks/item.md","title":"Item","fields":{"Status":"Done"},"created":"2026-08-08T00:00:00Z","updated":"2026-08-08T00:01:00Z"},"observedAt":"2026-08-08T00:02:00Z","sourceKind":"managed","routineRunId":"run-0","lineageDepth":1,"executionRunId":"run-1"}"#,
        ] {
            let payload: CollectionEventPayload = serde_json::from_str(stored).unwrap();
            assert_eq!(payload.item_path, "tasks/item.md");
            assert_eq!(payload.old_item.as_ref(), Some(&item));
            assert_eq!(serde_json::to_string(&payload).unwrap(), stored);
        }
        let snapshot_json = r#"{"repositoryPath":"/repo","collectionPath":"tasks","entryPath":"tasks/item.md","title":"Item","fields":{"Status":"Done"},"created":"2026-08-08T00:00:00Z","updated":"2026-08-08T00:01:00Z"}"#;
        assert_eq!(serde_json::to_string(&item).unwrap(), snapshot_json);
        assert_eq!(
            serde_json::from_str::<IndexedItemSnapshot>(snapshot_json).unwrap(),
            item
        );
    }

    #[test]
    fn event_key_material_is_portable_between_clones() {
        let change = ItemChange {
            event: CollectionEvent::FieldChanged,
            property_key: Some("Status".to_string()),
            old_value: Some(Value::String("Open".to_string())),
            new_value: Some(Value::String("Done".to_string())),
        };
        let mut first = snapshot("/clone-one");
        first.fields.insert("Priority".to_string(), Value::from(1));
        let mut second = snapshot("/clone-two");
        second.created = "2026-09-01T00:00:00Z".to_string();
        second.updated = "2026-09-01T00:01:00Z".to_string();
        second.fields.insert("Priority".to_string(), Value::from(2));
        assert_eq!(
            change.key_material(Some(&first), None),
            change.key_material(Some(&second), None)
        );
    }

    #[test]
    fn lineage_suppresses_self_and_stops_after_depth_three() {
        assert!(!lineage_allows(Some(&("routine-a".into(), 0)), "routine-a"));
        assert!(lineage_allows(Some(&("routine-a".into(), 2)), "routine-b"));
        assert!(!lineage_allows(Some(&("routine-a".into(), 3)), "routine-b"));
        assert!(lineage_allows(None, "routine-a"));
    }
}

#[cfg(test)]
mod projection_tests {
    use tempfile::tempdir;

    use super::*;
    use crate::page::dates::SystemGitDateExecutor;
    use crate::routines::model::{
        RoutineCatalogSnapshot, RoutineDiagnostic, RoutineOwnerDescriptor, RoutineOwnerKind,
    };
    use crate::routines::{operational, storage};

    fn snapshot(owner_path: &str, items: Vec<RoutineItem>) -> RoutineCatalogSnapshot {
        RoutineCatalogSnapshot {
            owner: RoutineOwnerDescriptor {
                kind: RoutineOwnerKind::Collection,
                space_id: "root".into(),
                owner_path: owner_path.into(),
            },
            routines: items,
            diagnostics: vec![RoutineDiagnostic::new("catalog", "diagnostic")],
            catalog_fingerprint: "catalog".into(),
            refreshed_at: "2026-08-06T00:00:00Z".into(),
        }
    }

    fn item(id: &str) -> RoutineItem {
        RoutineItem {
            routine_id: Some(id.into()),
            portable_id: Some("01arz3ndektsv4rrffq69g5fav".into()),
            filename: format!("{id}.md"),
            path: format!("tasks/.routines/{id}.md"),
            name: id.into(),
            name_conflict: None,
            description: None,
            enabled: None,
            trigger_type: None,
            trigger_summary: None,
            action_type: None,
            action_summary: None,
            executor: None,
            last_run_at: None,
            last_run_origin: None,
            next_run_at: None,
            last_run: None,
            fingerprint: format!("fingerprint:{id}"),
            execution_fingerprint: format!("execution:{id}"),
            definition: None,
            diagnostics: Vec::new(),
        }
    }

    async fn count(pool: &SqlitePool, table: &str) -> i64 {
        sqlx::query_scalar::<_, i64>(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn index_projection_reconciliation_preserves_operational_rows() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join("tasks")).unwrap();
        fs::write(
            temp.path().join("tasks/schema.yaml"),
            "columns:\n  - { name: Status, type: text }\nviews: []\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("tasks/item.md"),
            "---\ntitle: Item\nStatus: Open\n---\n",
        )
        .unwrap();
        let index_pool = crate::index::db::create_pool(&temp.path().join("index.db"))
            .await
            .unwrap();
        crate::index::db::ensure_schema(&index_pool).await.unwrap();
        crate::index::reindex::full_reindex(
            None::<&SystemGitDateExecutor>,
            &index_pool,
            temp.path(),
            &[],
        )
        .await
        .unwrap();
        let routines_pool = storage::open_pool(&temp.path().join("routines.db"), false)
            .await
            .unwrap()
            .pool;
        operational::replace_catalog_snapshot(
            &routines_pool,
            &snapshot("tasks", vec![item("kept")]),
        )
        .await
        .unwrap();
        sqlx::query("INSERT INTO routine_event_queue (queue_key, event_key, owner_path, routine_id, definition_fingerprint, event_type, entry_path, payload_json, observed_at, state) VALUES ('queued', 'event', 'tasks', 'kept', 'execution:kept', 'collection.entry_created', 'tasks/item.md', '{}', '2026-08-08T00:00:00Z', 'pending')")
            .execute(&routines_pool)
            .await
            .unwrap();

        reconcile_projection_from_index(&routines_pool, &index_pool, temp.path())
            .await
            .unwrap();
        assert_eq!(
            count(&routines_pool, "routine_observation_baseline").await,
            1
        );

        sqlx::query("DELETE FROM pages")
            .execute(&index_pool)
            .await
            .unwrap();
        reconcile_projection_from_index(&routines_pool, &index_pool, temp.path())
            .await
            .unwrap();

        assert_eq!(count(&routines_pool, "routine_definitions").await, 1);
        assert_eq!(count(&routines_pool, "routine_event_queue").await, 1);
        assert_eq!(
            count(&routines_pool, "routine_observation_baseline").await,
            0
        );
    }
}
