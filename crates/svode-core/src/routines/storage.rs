use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

use super::RoutineStoreError;
use crate::index::db::{self, QuarantineReason};

const SCHEMA_VERSION: i64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryEvidence {
    pub reason: &'static str,
    pub quarantine_files: Vec<String>,
}

pub struct OpenOutcome {
    pub pool: SqlitePool,
    pub recovery: Option<RecoveryEvidence>,
}

#[derive(Debug, PartialEq, Eq)]
enum SchemaStatus {
    Current,
    Uninitialized,
    Unsupported(Option<i64>),
}

pub async fn open_pool(
    db_path: &Path,
    previously_created: bool,
) -> Result<OpenOutcome, RoutineStoreError> {
    if !db_path.exists() {
        let pool = connect(db_path, true).await?;
        initialize_schema(&pool).await?;
        return Ok(OpenOutcome {
            pool,
            recovery: previously_created.then_some(RecoveryEvidence {
                reason: "missing",
                quarantine_files: Vec::new(),
            }),
        });
    }

    match connect(db_path, false).await {
        Ok(pool) => match schema_status(&pool).await {
            Ok(SchemaStatus::Current) => {
                add_run_columns(&pool).await?;
                Ok(OpenOutcome {
                    pool,
                    recovery: None,
                })
            }
            Ok(SchemaStatus::Unsupported(found)) => {
                db::close_pool(&pool).await;
                Err(RoutineStoreError::General(format!(
                    "unsupported routines database schema (found {found:?}, expected {SCHEMA_VERSION})"
                )))
            }
            Ok(SchemaStatus::Uninitialized) => {
                db::close_pool(&pool).await;
                replace_unreadable(db_path, previously_created).await
            }
            Err(error) if db::is_corrupt_database_error(&error) => {
                db::close_pool(&pool).await;
                replace_unreadable(db_path, previously_created).await
            }
            Err(error) => Err(error),
        },
        Err(error) if db::is_corrupt_database_error(&error) => {
            replace_unreadable(db_path, previously_created).await
        }
        Err(error) => Err(error),
    }
}

pub async fn reopen_current_pool(db_path: &Path) -> Result<SqlitePool, RoutineStoreError> {
    let pool = connect(db_path, false).await?;
    match schema_status(&pool).await {
        Ok(SchemaStatus::Current) => {
            if let Err(error) = add_run_columns(&pool).await {
                pool.close().await;
                return Err(error);
            }
            Ok(pool)
        }
        Ok(SchemaStatus::Uninitialized | SchemaStatus::Unsupported(_)) => {
            db::close_pool(&pool).await;
            Err(RoutineStoreError::General(format!(
                "routines database is unavailable: {}",
                db_path.display()
            )))
        }
        Err(error) => {
            pool.close().await;
            Err(error)
        }
    }
}

/// Startup can inspect and settle only an already current store. The normal
/// v1 reopen's additive DDL is not permission to migrate startup evidence.
pub(super) async fn reopen_existing_pool(db_path: &Path) -> Result<SqlitePool, RoutineStoreError> {
    // Do not assign journal_mode in the connect options: even a rejected
    // old/non-WAL file must not be converted into a new journal mode.
    let pool = connect_with(connect_options(db_path, false)).await?;
    let verified = async {
        let unavailable = || {
            RoutineStoreError::General(format!(
                "routines database is not an existing current store: {}",
                db_path.display()
            ))
        };
        if schema_status(&pool).await? != SchemaStatus::Current
            || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM schema_version")
                .fetch_one(&pool)
                .await?
                != 1
            || sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
                .fetch_one(&pool)
                .await?
                != "wal"
        {
            return Err(unavailable());
        }
        let present =
            sqlx::query_scalar::<_, String>("SELECT name FROM pragma_table_info('routine_runs')")
                .fetch_all(&pool)
                .await?;
        if RUN_COLUMNS
            .iter()
            .any(|column| !present.iter().any(|name| name == column))
        {
            return Err(unavailable());
        }
        // SQLite omits IF NOT EXISTS in its catalog. Require the very same
        // admission constraints/intent table the existing migration installs,
        // not merely a version number or any index with the expected name.
        let definitions =
            sqlx::query_scalar::<_, String>("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL")
                .fetch_all(&pool)
                .await?;
        let definitions: Vec<_> = definitions.iter().map(|sql| normalized(sql)).collect();
        for required in BASE_SCHEMA_DDL
            .iter()
            .copied()
            .chain(run_admission_indexes().iter().map(String::as_str))
            .chain(AUTOMATIC_ADMISSION_DDL)
        {
            if normalized(required) == normalized(&unsettled_index(ADMISSION_BLOCKER_PREDICATE))
                && definitions.contains(&normalized(&unsettled_index(LEGACY_SCOPE_PREDICATE)))
            {
                continue;
            }
            if !definitions.contains(&normalized(required)) {
                return Err(unavailable());
            }
        }
        // The reserved skip projection is optional only for historical
        // v1 files. When present it must have the exact additive schema,
        // not an unknown replacement table/view or a weaker primary key.
        let skip_schema = sqlx::query_scalar::<_, Option<String>>(
            "SELECT sql FROM sqlite_master WHERE lower(name) = 'routine_latest_skip'",
        )
        .fetch_optional(&pool)
        .await?;
        if skip_schema.is_some_and(|sql| {
            sql.is_none_or(|sql| normalized(&sql) != normalized(LATEST_SKIP_DDL))
        }) {
            return Err(unavailable());
        }
        let check = sqlx::query_scalar::<_, String>("PRAGMA quick_check")
            .fetch_all(&pool)
            .await?;
        if check != ["ok"] {
            return Err(unavailable());
        }
        Ok(())
    }
    .await;
    if let Err(error) = verified {
        pool.close().await;
        return Err(error);
    }
    Ok(pool)
}

/// Controlled, offline v0.0.11 compatibility check. No ordinary recovery
/// or quarantine is permitted. The supported predecessor has precisely
/// the base v1 schema with the four legacy launch columns and none of
/// the protected admission/skip schema. A partial former migration is
/// unknown, not a fresh predecessor.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
async fn verify_controlled_legacy_schema(pool: &SqlitePool) -> Result<(), RoutineStoreError> {
    let unavailable = || {
        RoutineStoreError::General(
            "The existing database is not an exact settled v0.0.11 Routines store".into(),
        )
    };
    if schema_status(pool).await? != SchemaStatus::Current
        || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM schema_version")
            .fetch_one(pool)
            .await?
            != 1
        || sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
            .fetch_one(pool)
            .await?
            != "wal"
        || sqlx::query_scalar::<_, String>("PRAGMA quick_check")
            .fetch_all(pool)
            .await?
            != ["ok"]
    {
        return Err(unavailable());
    }
    let normalize = |sql: &str| {
        let mut literal = false;
        sql.chars()
            .filter(|ch| {
                if *ch == '\'' {
                    literal = !literal;
                }
                literal || !ch.is_ascii_whitespace()
            })
            .collect::<String>()
    };
    let mut expected = BASE_SCHEMA_DDL
        .iter()
        .map(|sql| normalize(sql))
        .collect::<Vec<_>>();
    let runs = expected
        .iter_mut()
        .find(|sql| sql.starts_with("CREATETABLEroutine_runs("))
        .ok_or_else(unavailable)?;
    let suffix = runs.find(",admission_jsonTEXT").ok_or_else(unavailable)?;
    runs.truncate(suffix);
    runs.push(')');
    let mut actual =
        sqlx::query_scalar::<_, String>("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL")
            .fetch_all(pool)
            .await?
            .iter()
            .map(|sql| normalize(sql))
            .collect::<Vec<_>>();
    actual.sort();
    expected.sort();
    if actual != expected {
        return Err(unavailable());
    }
    super::operational::verify_controlled_legacy_run_inventory(pool).await
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn inspect_controlled_legacy_pool(
    db_path: &Path,
) -> Result<(), RoutineStoreError> {
    let pool = connect_with(connect_options(db_path, false).read_only(true)).await?;
    let result = verify_controlled_legacy_schema(&pool)
        .await
        .map_err(|error| RoutineStoreError::General(format!("{}: {error}", db_path.display())));
    pool.close().await;
    result
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn migrate_controlled_legacy_pool(
    db_path: &Path,
    recheck: impl AsyncFn() -> Result<(), RoutineStoreError>,
) -> Result<(), RoutineStoreError> {
    // Retain the existing additive schema owner; never call open_pool's
    // missing/corrupt replacement or assign a different journal mode.
    let pool = connect_with(connect_options(db_path, false)).await?;
    let result = async {
        recheck().await?;
        let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
        recheck().await?;
        // Re-observe after the actual writer lock wait. The write
        // transaction excludes any other schema-changing connection.
        verify_controlled_legacy_schema(&pool)
            .await
            .map_err(|error| {
                RoutineStoreError::General(format!("{}: {error}", db_path.display()))
            })?;
        recheck().await?;
        add_run_columns_in(&mut transaction).await?;
        recheck().await?;
        transaction.commit().await?;
        Ok(())
    }
    .await;
    pool.close().await;
    result
}

async fn replace_unreadable(
    db_path: &Path,
    previously_created: bool,
) -> Result<OpenOutcome, RoutineStoreError> {
    let quarantined = db::quarantine_database_family(db_path, QuarantineReason::Corrupt)?;
    let quarantine_files = quarantined
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    let pool = connect(db_path, true).await?;
    initialize_schema(&pool).await?;
    Ok(OpenOutcome {
        pool,
        recovery: previously_created.then_some(RecoveryEvidence {
            reason: "corrupt",
            quarantine_files,
        }),
    })
}

/// Open a file already reserved by the prepared store owner. The caller
/// checks the file incarnation around this open and before schema changes.
pub(super) async fn open_reserved_pool(db_path: &Path) -> Result<SqlitePool, RoutineStoreError> {
    connect(db_path, false).await
}

async fn connect(db_path: &Path, create_if_missing: bool) -> Result<SqlitePool, RoutineStoreError> {
    if create_if_missing && let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    connect_with(connect_options(db_path, create_if_missing).journal_mode(SqliteJournalMode::Wal))
        .await
}

fn connect_options(db_path: &Path, create_if_missing: bool) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(create_if_missing)
        .synchronous(SqliteSynchronous::Full)
        .busy_timeout(Duration::from_secs(5))
        .pragma("cache_size", "-4000")
}

async fn connect_with(options: SqliteConnectOptions) -> Result<SqlitePool, RoutineStoreError> {
    Ok(SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await?)
}

async fn schema_status(pool: &SqlitePool) -> Result<SchemaStatus, RoutineStoreError> {
    let exists: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_version')",
    )
    .fetch_one(pool)
    .await?;
    if exists == 0 {
        let tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_one(pool)
        .await?;
        return Ok(if tables == 0 {
            SchemaStatus::Uninitialized
        } else {
            SchemaStatus::Unsupported(None)
        });
    }
    let version = sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version LIMIT 1")
        .fetch_optional(pool)
        .await?;
    Ok(if version == Some(SCHEMA_VERSION) {
        SchemaStatus::Current
    } else {
        SchemaStatus::Unsupported(version)
    })
}

/// Nullable columns added to existing stores without bumping the version.
/// Earlier readers ignore them. Writer activation is a separate gate: this
/// additive schema alone cannot protect against a runtime unaware of admission.
const RUN_COLUMNS: [&str; 10] = [
    "launch_transport",
    "terminal_choice",
    "terminal_choice_detail",
    "launch_refusal",
    "admission_json",
    "operation_key",
    "first_prompt_at",
    "reason_code_json",
    "execution_scope_json",
    "scope_cessation_at",
];

// A structurally invalid release timestamp is not evidence either. The
// row decoder additionally validates the typed admission and scope binding.
const LEGACY_SCOPE_PREDICATE: &str = "admission_json IS NOT NULL AND (terminal_status IS NULL OR (execution_scope_json IS NOT NULL AND (
    scope_cessation_at IS NULL
    OR scope_cessation_at IS NOT strftime('%Y-%m-%dT%H:%M:%SZ', scope_cessation_at)
    OR terminal_status NOT IN ('done', 'failed', 'stopped', 'interrupted', 'needs_input')
    OR terminal_observed_at IS NULL
    OR terminal_observed_at IS NOT strftime('%Y-%m-%dT%H:%M:%SZ', terminal_observed_at)
    OR updated_at IS NOT strftime('%Y-%m-%dT%H:%M:%SZ', updated_at)
    OR scope_cessation_at < terminal_observed_at
    OR scope_cessation_at < updated_at
)))";

fn normalized(sql: &str) -> String {
    let mut literal = false;
    sql.replacen(" IF NOT EXISTS ", " ", 1)
        .chars()
        .filter(|character| {
            if *character == '\'' {
                literal = !literal;
            }
            literal || !character.is_ascii_whitespace()
        })
        .collect::<String>()
}

fn unsettled_index(predicate: &str) -> String {
    format!(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_routine_runs_unsettled ON routine_runs(owner_path, routine_id) WHERE {predicate}"
    )
}

fn run_admission_indexes() -> [String; 2] {
    [
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_routine_runs_operation_key ON routine_runs(owner_path, routine_id, operation_key) WHERE operation_key IS NOT NULL".into(),
        unsettled_index(ADMISSION_BLOCKER_PREDICATE),
    ]
}

pub(super) const ADMISSION_BLOCKER_PREDICATE: &str =
    "admission_json IS NOT NULL AND terminal_status IS NULL";

pub(super) async fn has_legacy_scope_index(pool: &SqlitePool) -> Result<bool, RoutineStoreError> {
    let sql = sqlx::query_scalar::<_, String>(
        "SELECT sql FROM sqlite_master WHERE name='idx_routine_runs_unsettled'",
    )
    .fetch_one(pool)
    .await?;
    let actual = normalized(&sql);
    if actual == normalized(&unsettled_index(ADMISSION_BLOCKER_PREDICATE)) {
        Ok(false)
    } else if actual == normalized(&unsettled_index(LEGACY_SCOPE_PREDICATE)) {
        Ok(true)
    } else {
        Err(RoutineStoreError::General(
            "Unknown Routine admission index".into(),
        ))
    }
}

pub(super) async fn migrate_pending_runs(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<(), RoutineStoreError> {
    let unsupported = || {
        RoutineStoreError::General(
            "Cannot change Routine admission: unrecognized routines.db schema or indexes".into(),
        )
    };
    let [key, pending] = run_admission_indexes();
    let previous = unsettled_index(LEGACY_SCOPE_PREDICATE);
    let mut catalog = sqlx::query_scalar::<_, String>(
        "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT GLOB 'sqlite_*'",
    )
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|sql| normalized(&sql))
    .collect::<std::collections::BTreeSet<_>>();
    for required in BASE_SCHEMA_DDL
        .iter()
        .copied()
        .chain(AUTOMATIC_ADMISSION_DDL)
        .chain([key.as_str()])
    {
        if !catalog.remove(&normalized(required)) {
            return Err(unsupported());
        }
    }
    catalog.remove(&normalized(LATEST_SKIP_DDL));
    let replace = catalog.remove(&normalized(&previous));
    if (!replace && !catalog.remove(&normalized(&pending)))
        || !catalog.is_empty()
        || sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
            .fetch_all(&mut **tx)
            .await?
            != [SCHEMA_VERSION]
    {
        return Err(unsupported());
    }
    // Do not release a reservation on the strength of a malformed
    // outcome. Legacy rows without admission keep their original history.
    if let Some(id) = sqlx::query_scalar::<_, String>(
        "SELECT routine_run_id FROM routine_runs WHERE
         (admission_json IS NULL AND operation_key IS NOT NULL) OR
         (admission_json IS NOT NULL AND (
            NOT json_valid(admission_json)
            OR terminal_status NOT IN ('done','failed','stopped','interrupted','needs_input')
            OR (terminal_status IS NULL AND (session_status IS NULL OR session_status NOT IN ('running','requires_action')))
            OR (terminal_status IS NULL) != (terminal_observed_at IS NULL)
            OR (terminal_status IS NOT NULL AND session_status IS NOT NULL)
         )) LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await?
    {
        return Err(RoutineStoreError::General(format!(
            "Cannot change Routine admission: inconsistent run {id}"
        )));
    }
    if replace {
        sqlx::query("DROP INDEX idx_routine_runs_unsettled")
            .execute(&mut **tx)
            .await?;
        sqlx::query(&pending).execute(&mut **tx).await?;
    }
    Ok(())
}

// The automatic admission journal is local operational evidence, not a
// new coordination ref or another definition/queue store. A remote intent
// has a saved request before CAS; only a conclusive winner can turn it into
// a run. Resolved keys are retained for at-most-one even after lease expiry.
const AUTOMATIC_ADMISSION_DDL: [&str; 2] = [
    r#"CREATE TABLE IF NOT EXISTS routine_automatic_admissions (
        run_key TEXT PRIMARY KEY,
        owner_path TEXT NOT NULL,
        routine_id TEXT NOT NULL,
        attempt_json TEXT,
        intent_json TEXT,
        routine_run_id TEXT UNIQUE,
        event_queue_key TEXT,
        phase TEXT NOT NULL CHECK(phase IN ('prepared', 'intent', 'admitted', 'action_permitted', 'lost')),
        CHECK(
            (phase IN ('prepared', 'intent') AND attempt_json IS NOT NULL AND intent_json IS NOT NULL AND routine_run_id IS NULL)
            OR (phase IN ('admitted', 'action_permitted') AND intent_json IS NULL AND routine_run_id IS NOT NULL)
            OR (phase = 'lost' AND attempt_json IS NOT NULL AND intent_json IS NULL AND routine_run_id IS NULL)
        )
    )"#,
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_routine_automatic_intent ON routine_automatic_admissions(owner_path, routine_id) WHERE phase IN ('prepared', 'intent')",
];

// Additive v1 projection, absent in historical stores. Recovery-only
// startup need not migrate it: an actual confirmed skip may create this
// table in the same existing writer transaction that advances its trigger.
pub(super) const LATEST_SKIP_DDL: &str = r#"CREATE TABLE IF NOT EXISTS routine_latest_skip (
    owner_path TEXT NOT NULL,
    routine_id TEXT NOT NULL,
    nominal_at TEXT NOT NULL,
    reason TEXT NOT NULL,
    PRIMARY KEY (owner_path, routine_id)
)"#;

async fn add_run_columns(pool: &SqlitePool) -> Result<(), RoutineStoreError> {
    // Serialise additive migration across independent processes.
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let has_scope_column = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('routine_runs') WHERE name='scope_cessation_at')"
    ).fetch_one(&mut *transaction).await?;
    if has_scope_column {
        migrate_pending_runs(&mut transaction).await?;
    } else {
        let prior = sqlx::query_scalar::<_, String>(
            "SELECT sql FROM sqlite_master WHERE name='idx_routine_runs_unsettled'",
        )
        .fetch_optional(&mut *transaction)
        .await?;
        if prior.is_some_and(|sql| {
            normalized(&sql) != normalized(&unsettled_index(ADMISSION_BLOCKER_PREDICATE))
        }) {
            return Err(RoutineStoreError::General(
                "Unknown Routine admission index".into(),
            ));
        }
    }
    add_run_columns_in(&mut transaction).await?;
    if !has_scope_column {
        migrate_pending_runs(&mut transaction).await?;
    }
    transaction.commit().await?;
    Ok(())
}

async fn add_run_columns_in(
    transaction: &mut sqlx::SqliteConnection,
) -> Result<(), RoutineStoreError> {
    let present =
        sqlx::query_scalar::<_, String>("SELECT name FROM pragma_table_info('routine_runs')")
            .fetch_all(&mut *transaction)
            .await?;
    for column in RUN_COLUMNS {
        if !present.iter().any(|name| name == column) {
            sqlx::query(&format!(
                "ALTER TABLE routine_runs ADD COLUMN {column} TEXT"
            ))
            .execute(&mut *transaction)
            .await?;
        }
    }
    for statement in run_admission_indexes() {
        sqlx::query(&statement).execute(&mut *transaction).await?;
    }
    for statement in AUTOMATIC_ADMISSION_DDL {
        sqlx::query(statement).execute(&mut *transaction).await?;
    }
    sqlx::query(LATEST_SKIP_DDL)
        .execute(&mut *transaction)
        .await?;
    Ok(())
}

const BASE_SCHEMA_DDL: &[&str] = &[
    "CREATE TABLE schema_version (version INTEGER NOT NULL)",
    r#"
        CREATE TABLE routine_definitions (
            owner_path TEXT NOT NULL,
            routine_id TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            row_json TEXT NOT NULL,
            refreshed_at TEXT NOT NULL,
            PRIMARY KEY (owner_path, routine_id)
        )
        "#,
    "CREATE INDEX idx_routine_definitions_owner ON routine_definitions(owner_path)",
    r#"
        CREATE TABLE routine_observation_baseline (
            entry_path TEXT PRIMARY KEY,
            snapshot_json TEXT NOT NULL,
            observed_at TEXT NOT NULL
        )
        "#,
    r#"
        CREATE TABLE routine_runs (
            routine_run_id TEXT PRIMARY KEY,
            routine_id TEXT NOT NULL,
            owner_path TEXT NOT NULL,
            trigger_type TEXT NOT NULL,
            definition_fingerprint TEXT NOT NULL,
            definition_json TEXT NOT NULL,
            launch_id TEXT NOT NULL UNIQUE,
            pty_id TEXT,
            source TEXT NOT NULL,
            source_session_id TEXT,
            agent_session_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            terminal_status TEXT,
            terminal_exit_code INTEGER,
            terminal_reason TEXT,
            terminal_observed_at TEXT,
            session_status TEXT,
            updated_at TEXT NOT NULL,
            launch_transport TEXT,
            terminal_choice TEXT,
            terminal_choice_detail TEXT,
            launch_refusal TEXT,
            admission_json TEXT,
            operation_key TEXT,
            first_prompt_at TEXT,
            reason_code_json TEXT,
            execution_scope_json TEXT,
            scope_cessation_at TEXT
        )
        "#,
    "CREATE INDEX idx_routine_runs_owner_routine ON routine_runs(owner_path, routine_id, created_at DESC)",
    "CREATE INDEX idx_routine_runs_launch ON routine_runs(launch_id)",
    r#"
        CREATE TABLE routine_schedule_state (
            owner_path TEXT NOT NULL,
            routine_id TEXT NOT NULL,
            definition_fingerprint TEXT NOT NULL,
            checkpoint_at TEXT NOT NULL,
            next_run_at TEXT NOT NULL,
            PRIMARY KEY (owner_path, routine_id)
        )
        "#,
    "CREATE TABLE routine_owner_roots (owner_path TEXT PRIMARY KEY)",
    r#"
        CREATE TABLE routine_automatic_leases (
            run_key TEXT PRIMARY KEY,
            routine_id TEXT NOT NULL,
            leased_at TEXT NOT NULL,
            expires_at TEXT NOT NULL
        )
        "#,
    r#"
        CREATE TABLE routine_remote_claims (
            run_key TEXT PRIMARY KEY,
            owner_path TEXT NOT NULL,
            routine_id TEXT NOT NULL,
            definition_fingerprint TEXT NOT NULL,
            claimed_by TEXT NOT NULL,
            claimed_at TEXT NOT NULL
        )
        "#,
    "CREATE INDEX idx_routine_remote_claims_owner_routine ON routine_remote_claims(owner_path, routine_id, claimed_at DESC)",
    r#"
        CREATE TABLE routine_event_queue (
            queue_key TEXT PRIMARY KEY,
            event_key TEXT NOT NULL,
            owner_path TEXT NOT NULL,
            routine_id TEXT NOT NULL,
            definition_fingerprint TEXT NOT NULL,
            event_type TEXT NOT NULL,
            entry_path TEXT NOT NULL,
            property_key TEXT,
            payload_json TEXT NOT NULL,
            observed_at TEXT NOT NULL,
            state TEXT NOT NULL DEFAULT 'pending'
        )
        "#,
    "CREATE INDEX idx_routine_event_queue_pending ON routine_event_queue(state, observed_at)",
    "CREATE INDEX idx_routine_event_queue_event ON routine_event_queue(event_key)",
];

pub async fn initialize_schema(pool: &SqlitePool) -> Result<(), RoutineStoreError> {
    match schema_status(pool).await? {
        SchemaStatus::Current => return add_run_columns(pool).await,
        SchemaStatus::Uninitialized => {}
        SchemaStatus::Unsupported(found) => {
            return Err(RoutineStoreError::General(format!(
                "unsupported routines database schema (found {found:?}, expected {SCHEMA_VERSION})"
            )));
        }
    }
    for statement in BASE_SCHEMA_DDL {
        sqlx::query(statement).execute(pool).await?;
    }
    for statement in run_admission_indexes() {
        sqlx::query(&statement).execute(pool).await?;
    }
    for statement in AUTOMATIC_ADMISSION_DDL {
        sqlx::query(statement).execute(pool).await?;
    }
    sqlx::query(LATEST_SKIP_DDL).execute(pool).await?;
    sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
        .bind(SCHEMA_VERSION)
        .execute(pool)
        .await?;
    Ok(())
}

pub fn database_path(space_dir: &Path) -> PathBuf {
    space_dir.join(".svode").join("routines.db")
}

#[cfg(test)]
pub(super) async fn install_legacy_scope_index(pool: &SqlitePool) {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("DROP INDEX idx_routine_runs_unsettled")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(&unsettled_index(LEGACY_SCOPE_PREDICATE))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pending_run_index_rollback_and_reopen_preserve_the_original_constraints() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let db = open_pool(&path, false).await.unwrap().pool;
        install_legacy_scope_index(&db).await;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        migrate_pending_runs(&mut tx).await.unwrap();
        assert!(
            sqlx::query("INSERT INTO schema_version VALUES(NULL)")
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await.unwrap();
        db.close().await;
        let db = reopen_existing_pool(&path).await.unwrap();
        for _ in 0..2 {
            let mut tx = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
            migrate_pending_runs(&mut tx).await.unwrap();
            tx.commit().await.unwrap();
        }
        let sql: String = sqlx::query_scalar(
            "SELECT sql FROM sqlite_master WHERE name='idx_routine_runs_unsettled'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(
            normalized(&sql),
            normalized(&unsettled_index(ADMISSION_BLOCKER_PREDICATE))
        );
    }

    #[tokio::test]
    async fn pending_run_index_recognizes_the_existing_additive_upgrade() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let db = open_pool(&path, false).await.unwrap().pool;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        for statement in [
            "DROP INDEX idx_routine_runs_unsettled",
            "ALTER TABLE routine_runs DROP COLUMN scope_cessation_at",
            &unsettled_index(ADMISSION_BLOCKER_PREDICATE),
        ] {
            sqlx::query(statement).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
        db.close().await;
        let db = reopen_current_pool(&path).await.unwrap();
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        migrate_pending_runs(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn pending_run_index_refuses_unknown_stores_without_repairing_them() {
        for change in [
            "UPDATE schema_version SET version=2",
            "DROP INDEX idx_routine_runs_operation_key",
            "CREATE TABLE unexpected (x)",
            "DROP INDEX idx_routine_runs_unsettled; CREATE INDEX idx_routine_runs_unsettled ON routine_runs(owner_path)",
            "INSERT INTO routine_runs(routine_run_id,routine_id,owner_path,trigger_type,definition_fingerprint,definition_json,launch_id,source,agent_session_id,created_at,terminal_status,updated_at,admission_json) VALUES ('bad','r','.','manual','fp','{}','launch','agent','session','old','done','old','{}')",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let db = open_pool(&temp.path().join("routines.db"), false)
                .await
                .unwrap()
                .pool;
            let mut setup = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
            if change.starts_with("INSERT") {
                migrate_pending_runs(&mut setup).await.unwrap();
            }
            for statement in change.split(';') {
                sqlx::query(statement).execute(&mut *setup).await.unwrap();
            }
            setup.commit().await.unwrap();
            let schema = "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name";
            let before = sqlx::query_scalar::<_, String>(schema)
                .fetch_all(&db)
                .await
                .unwrap();
            let mut tx = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
            let error = migrate_pending_runs(&mut tx).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Cannot change Routine admission")
            );
            tx.rollback().await.unwrap();
            assert_eq!(
                before,
                sqlx::query_scalar::<_, String>(schema)
                    .fetch_all(&db)
                    .await
                    .unwrap()
            );
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[tokio::test]
    async fn pending_run_index_preserves_imported_unknown_history() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let old = controlled_legacy_fixture(&path).await;
        sqlx::query("INSERT INTO routine_runs(routine_run_id,routine_id,owner_path,trigger_type,definition_fingerprint,definition_json,launch_id,source,agent_session_id,created_at,terminal_status,terminal_observed_at,updated_at) VALUES ('legacy','r','.','manual','fp','{}','launch','agent','session','old','unknown','2026-09-01T10:01:00Z','old')")
            .execute(&old).await.unwrap();
        old.close().await;
        migrate_controlled_legacy_pool(&path, async || Ok(()))
            .await
            .unwrap();
        let db = reopen_existing_pool(&path).await.unwrap();
        let before = super::super::operational::read_run_by_id(&db, "legacy")
            .await
            .unwrap()
            .unwrap();
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        migrate_pending_runs(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            super::super::operational::read_run_by_id(&db, "legacy")
                .await
                .unwrap(),
            Some(before)
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    async fn controlled_legacy_fixture(path: &Path) -> SqlitePool {
        // v0.0.11 uses exactly the shared base schema minus the protected
        // columns. Use its original predecessor DDL, not a current DB with
        // rows removed, so both catalog and additive compatibility are tested.
        let pool = connect(path, true).await.unwrap();
        for ddl in BASE_SCHEMA_DDL {
            let predecessor;
            let ddl = if let Some((old, _)) = ddl.split_once(",\n            admission_json TEXT") {
                predecessor = format!("{old}\n        )");
                predecessor.as_str()
            } else {
                ddl
            };
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
        sqlx::query("INSERT INTO schema_version VALUES (1)")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[tokio::test]
    async fn controlled_legacy_additive_open_retains_original_rows_and_refuses_repeat() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let old = controlled_legacy_fixture(&path).await;
        sqlx::query("INSERT INTO routine_runs(routine_run_id,routine_id,owner_path,trigger_type,definition_fingerprint,definition_json,launch_id,source,agent_session_id,created_at,terminal_status,updated_at) VALUES ('old-run','r','.','schedule','fp','{}','old-launch','agent','session','old','done','old')")
            .execute(&old).await.unwrap();
        sqlx::query("INSERT INTO routine_schedule_state VALUES ('.', 'r', 'fp', 'old', 'next')")
            .execute(&old)
            .await
            .unwrap();
        old.close().await;
        inspect_controlled_legacy_pool(&path).await.unwrap();
        assert!(reopen_existing_pool(&path).await.is_err());
        migrate_controlled_legacy_pool(&path, async || Ok(()))
            .await
            .unwrap();
        let current = reopen_existing_pool(&path).await.unwrap();
        let row: (String, String) = sqlx::query_as(
            "SELECT checkpoint_at, next_run_at FROM routine_schedule_state WHERE routine_id='r'",
        )
        .fetch_one(&current)
        .await
        .unwrap();
        assert_eq!(row, ("old".to_owned(), "next".to_owned()));
        let old_run = super::super::operational::read_run_by_id(&current, "old-run")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old_run.launch_id, "old-launch");
        assert!(old_run.admission.is_none());
        assert!(
            super::super::operational::read_recovery_blockers(&current)
                .await
                .unwrap()
                .is_empty()
        );
        current.close().await;
        assert!(inspect_controlled_legacy_pool(&path).await.is_err());
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[tokio::test]
    async fn controlled_legacy_preserves_observed_unknown_manual_terminal_history() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let old = controlled_legacy_fixture(&path).await;
        for trigger in ["manual", "schedule", "event"] {
            for transport in [None, Some("acp"), Some("terminal")] {
                sqlx::query("INSERT INTO routine_runs VALUES (?, 'r', '.', ?, 'fp', '{}', ?, 'pty', 'agent', 'source-session', 'session', 'old', 'unknown', 9, 'prior diagnostic', '2026-09-01T10:01:00Z', NULL, 'old', ?, 'choice', 'detail', 'prior refusal')")
                    .bind(format!("{trigger}-{transport:?}")).bind(trigger).bind(uuid::Uuid::new_v4().to_string()).bind(transport).execute(&old).await.unwrap();
            }
        }
        for status in ["done", "stopped", "failed"] {
            for (terminal, session) in [
                (Some(status), None),
                (None, Some(status)),
                (Some("unknown"), Some(status)),
            ] {
                sqlx::query("INSERT INTO routine_runs(routine_run_id,routine_id,owner_path,trigger_type,definition_fingerprint,definition_json,launch_id,source,agent_session_id,created_at,terminal_status,session_status,updated_at) VALUES (?, 'r', '.', 'manual', 'fp', '{}', ?, 'agent', 'session', 'old', ?, ?, 'old')")
                    .bind(format!("{terminal:?}-{session:?}")).bind(uuid::Uuid::new_v4().to_string()).bind(terminal).bind(session).execute(&old).await.unwrap();
            }
        }
        let columns = sqlx::query_scalar::<_, String>(
            "SELECT name FROM pragma_table_info('routine_runs') ORDER BY cid",
        )
        .fetch_all(&old)
        .await
        .unwrap()
        .join(",");
        let snapshot =
            format!("SELECT json_array({columns}) FROM routine_runs ORDER BY routine_run_id");
        let before = sqlx::query_scalar::<_, String>(&snapshot)
            .fetch_all(&old)
            .await
            .unwrap();
        old.close().await;
        inspect_controlled_legacy_pool(&path).await.unwrap();
        migrate_controlled_legacy_pool(&path, async || Ok(()))
            .await
            .unwrap();
        let current = reopen_existing_pool(&path).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>(&snapshot)
                .fetch_all(&current)
                .await
                .unwrap(),
            before
        );
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs WHERE admission_json IS NULL AND operation_key IS NULL AND execution_scope_json IS NULL").fetch_one(&current).await.unwrap(),18);
        assert!(
            super::super::operational::read_recovery_blockers(&current)
                .await
                .unwrap()
                .is_empty()
        );
        use crate::routines::model::{
            RoutineHistorySource, RoutineOwnerDescriptor, RoutineOwnerKind,
            RoutineRunTerminalStatus,
        };
        let history = super::super::operational::read_history_page(
            &current,
            RoutineHistorySource {
                machine_id: uuid::Uuid::new_v4(),
                project_id: "project".into(),
                owner: RoutineOwnerDescriptor {
                    kind: RoutineOwnerKind::Space,
                    space_id: "space".into(),
                    owner_path: ".".into(),
                },
                routine_id: "r".into(),
            },
            None,
            18,
            |_| false,
        )
        .await
        .unwrap();
        assert_eq!(history.entries.len(), 18);
        for entry in history.entries {
            assert!(entry.live_state.is_none() && entry.runtime.is_none());
            if entry.routine_run_id.starts_with("manual-")
                || entry.routine_run_id.starts_with("schedule-")
                || entry.routine_run_id.starts_with("event-")
            {
                assert_eq!(entry.outcome, Some(RoutineRunTerminalStatus::Unknown));
            }
        }
        current.close().await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[tokio::test]
    async fn controlled_legacy_refuses_unverified_unknown_runs() {
        for change in [
            "terminal_status=NULL",
            "session_status='active', terminal_status='done'",
            "session_status='unknown'",
            "terminal_observed_at=NULL",
            "terminal_observed_at='not a timestamp'",
            "terminal_observed_at='2026-09-01T24:00:00Z'",
            "terminal_observed_at='2026-02-29T10:01:00Z'",
            "terminal_observed_at='2026-09-01T10:01:00.001Z'",
            "terminal_observed_at='2026-09-01T10:01:00+00:00'",
            "terminal_observed_at='2026-09-01 10:01:00Z'",
            "trigger_type='other'",
            "launch_transport='runtime'",
            "routine_run_id=x'ff'",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("routines.db");
            let old = controlled_legacy_fixture(&path).await;
            sqlx::query("INSERT INTO routine_runs(routine_run_id,routine_id,owner_path,trigger_type,definition_fingerprint,definition_json,launch_id,source,agent_session_id,created_at,terminal_status,terminal_observed_at,updated_at) VALUES ('old-run','r','.','manual','fp','{}','launch','agent','session','old','unknown','2026-09-01T10:01:00Z','old')")
                .execute(&old).await.unwrap();
            sqlx::query(&format!("UPDATE routine_runs SET {change}"))
                .execute(&old)
                .await
                .unwrap();
            old.close().await;
            for error in [
                inspect_controlled_legacy_pool(&path).await.unwrap_err(),
                migrate_controlled_legacy_pool(&path, async || Ok(()))
                    .await
                    .unwrap_err(),
            ] {
                let message = error.to_string();
                assert!(
                    message.contains(path.to_str().unwrap()) && message.contains("routine_run_id="),
                    "{change}: {message}"
                );
                if !change.starts_with("routine_run_id") {
                    assert!(message.contains("old-run"), "{message}");
                }
            }
            assert!(reopen_existing_pool(&path).await.is_err());
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[tokio::test]
    async fn controlled_legacy_refuses_unknown_schema_and_rolls_back_changed_source() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let old = controlled_legacy_fixture(&path).await;
        old.close().await;
        let checks = std::sync::atomic::AtomicUsize::new(0);
        assert!(
            migrate_controlled_legacy_pool(&path, async || {
                if checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3 {
                    Ok(())
                } else {
                    Err(RoutineStoreError::General(
                        "fixture physical source changed".into(),
                    ))
                }
            })
            .await
            .is_err()
        );
        inspect_controlled_legacy_pool(&path).await.unwrap();
        let old = connect_with(connect_options(&path, false)).await.unwrap();
        sqlx::query("INSERT INTO routine_runs(routine_run_id,routine_id,owner_path,trigger_type,definition_fingerprint,definition_json,launch_id,source,agent_session_id,created_at,updated_at) VALUES ('unsettled','r','.','schedule','fp','{}','launch','agent','session','old','old')")
            .execute(&old).await.unwrap();
        old.close().await;
        assert!(inspect_controlled_legacy_pool(&path).await.is_err());
        assert!(
            migrate_controlled_legacy_pool(&path, async || Ok(()))
                .await
                .is_err()
        );
        let old = connect_with(connect_options(&path, false)).await.unwrap();
        sqlx::query(
            "UPDATE routine_runs SET terminal_status='done' WHERE routine_run_id='unsettled'",
        )
        .execute(&old)
        .await
        .unwrap();
        old.close().await;
        inspect_controlled_legacy_pool(&path).await.unwrap();
        let old = connect_with(connect_options(&path, false)).await.unwrap();
        sqlx::query("CREATE TABLE unknown_legacy_state (value TEXT)")
            .execute(&old)
            .await
            .unwrap();
        old.close().await;
        assert!(inspect_controlled_legacy_pool(&path).await.is_err());
        assert!(
            migrate_controlled_legacy_pool(&path, async || Ok(()))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn latest_confirmed_skip_is_additive_atomic_monotonic_and_survives_reopen() {
        use crate::routines::{
            model::{RoutineSkipReason, RoutineSkipRecord},
            operational::{
                RoutineScheduleState, compare_schedule_with_skip, latest_confirmed_skip,
                next_pending_event, retire_invalid_scheduler_event, schedule_state,
                write_schedule_state,
            },
        };
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let pool = open_pool(&path, false).await.unwrap().pool;
        sqlx::query("DROP TABLE routine_latest_skip")
            .execute(&pool)
            .await
            .unwrap();
        let before = RoutineScheduleState {
            definition_fingerprint: "fp".into(),
            checkpoint_at: "2026-08-01T00:00:00Z".into(),
            next_run_at: "2026-08-01T09:00:00Z".into(),
        };
        let after = RoutineScheduleState {
            checkpoint_at: "2026-08-02T12:00:00Z".into(),
            next_run_at: "2026-08-03T09:00:00Z".into(),
            ..before.clone()
        };
        write_schedule_state(
            &pool,
            ".",
            "routine",
            "fp",
            &before.checkpoint_at,
            &before.next_run_at,
        )
        .await
        .unwrap();
        pool.close().await;
        let pool = reopen_existing_pool(&path).await.unwrap();
        assert_eq!(
            latest_confirmed_skip(&pool, ".", "routine").await.unwrap(),
            None
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM sqlite_master WHERE name='routine_latest_skip'"
            )
            .fetch_one(&pool)
            .await
            .unwrap(),
            0,
            "recovery-only open does not migrate"
        );
        let skip = RoutineSkipRecord::new(
            "2026-08-02T09:00:00Z".parse().unwrap(),
            RoutineSkipReason::MissedSchedulePolicy,
        );
        assert!(
            compare_schedule_with_skip(&pool, ".", "routine", &before, &after, &skip)
                .await
                .unwrap()
        );
        assert_eq!(
            latest_confirmed_skip(&pool, ".", "routine").await.unwrap(),
            Some(skip.clone())
        );
        assert!(
            !compare_schedule_with_skip(&pool, ".", "routine", &before, &after, &skip)
                .await
                .unwrap()
        );

        // A failure after changing the checkpoint but before the skip row
        // commits cannot leave an advanced checkpoint without evidence.
        let later = RoutineScheduleState {
            checkpoint_at: "2026-08-03T12:00:00Z".into(),
            next_run_at: "2026-08-04T09:00:00Z".into(),
            ..after.clone()
        };
        let later_skip = RoutineSkipRecord::new(
            "2026-08-03T09:00:00Z".parse().unwrap(),
            RoutineSkipReason::MissedSchedulePolicy,
        );
        sqlx::query("CREATE TRIGGER fail_skip BEFORE INSERT ON routine_latest_skip BEGIN SELECT RAISE(ABORT, 'fixture crash boundary'); END")
            .execute(&pool).await.unwrap();
        assert!(
            compare_schedule_with_skip(&pool, ".", "routine", &after, &later, &later_skip)
                .await
                .is_err()
        );
        assert_eq!(
            schedule_state(&pool, ".", "routine").await.unwrap(),
            Some(after)
        );
        assert_eq!(
            latest_confirmed_skip(&pool, ".", "routine").await.unwrap(),
            Some(skip.clone())
        );

        // A failed confirmed event skip rolls back queue retirement too.
        for (key, observed) in [
            ("old", "2026-08-01T09:00:00.123Z"),
            ("new", "2026-08-04T09:00:00.456Z"),
        ] {
            sqlx::query("INSERT INTO routine_event_queue(queue_key,event_key,owner_path,routine_id,definition_fingerprint,event_type,entry_path,payload_json,observed_at,state) VALUES(?,?,'.','routine','fp','collection.entry_created','item.md','{}',?,'pending')")
                .bind(key).bind(key).bind(observed).execute(&pool).await.unwrap();
        }
        let old = next_pending_event(&pool, ".").await.unwrap().unwrap();
        assert!(retire_invalid_scheduler_event(&pool, &old).await.is_err());
        assert_eq!(
            next_pending_event(&pool, ".").await.unwrap(),
            Some(old.clone())
        );
        sqlx::query("DROP TRIGGER fail_skip")
            .execute(&pool)
            .await
            .unwrap();
        assert!(retire_invalid_scheduler_event(&pool, &old).await.unwrap());
        assert_eq!(
            latest_confirmed_skip(&pool, ".", "routine").await.unwrap(),
            Some(skip)
        );
        assert!(!retire_invalid_scheduler_event(&pool, &old).await.unwrap());
        let new = next_pending_event(&pool, ".").await.unwrap().unwrap();
        assert!(retire_invalid_scheduler_event(&pool, &new).await.unwrap());
        assert_eq!(next_pending_event(&pool, ".").await.unwrap(), None);
        pool.close().await;
        let pool = reopen_existing_pool(&path).await.unwrap();
        let expected = RoutineSkipRecord::new(
            "2026-08-04T09:00:00.456Z".parse().unwrap(),
            RoutineSkipReason::InvalidPendingEvent,
        );
        assert_eq!(
            latest_confirmed_skip(&pool, ".", "routine").await.unwrap(),
            Some(expected)
        );
        assert_eq!(
            latest_confirmed_skip(&pool, "another", "routine")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_latest_skip")
                .fetch_one(&pool)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&pool)
                .await
                .unwrap(),
            1
        );
        // Historical readers still consume the same v1 checkpoint shape;
        // the new projection is not a run or change to their query.
        assert_eq!(
            schedule_state(&pool, ".", "routine")
                .await
                .unwrap()
                .unwrap()
                .checkpoint_at,
            "2026-08-02T12:00:00Z"
        );
        sqlx::query("DROP TABLE routine_latest_skip")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE routine_latest_skip(owner_path TEXT, routine_id TEXT, nominal_at TEXT, reason TEXT)")
            .execute(&pool).await.unwrap();
        pool.close().await;
        assert!(reopen_existing_pool(&path).await.is_err());
        let preserved = connect(&path, false).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pragma_table_info('routine_latest_skip') WHERE pk > 0"
            )
            .fetch_one(&preserved)
            .await
            .unwrap(),
            0,
            "strict verification never repairs malformed optional projection"
        );
    }

    #[tokio::test]
    async fn unsupported_schema_is_left_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let pool = connect(&path, true).await.unwrap();
        sqlx::query("CREATE TABLE schema_version (version INTEGER NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO schema_version VALUES (99)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        assert!(open_pool(&path, true).await.is_err());
        let pool = connect(&path, false).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&pool)
                .await
                .unwrap(),
            99
        );
    }

    #[tokio::test]
    async fn missing_or_corrupt_previous_store_returns_recovery_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing-routines.db");
        let missing_outcome = open_pool(&missing, true).await.unwrap();
        assert_eq!(missing_outcome.recovery.unwrap().reason, "missing");
        missing_outcome.pool.close().await;

        let corrupt = temp.path().join("corrupt-routines.db");
        std::fs::write(&corrupt, "not sqlite").unwrap();
        let corrupt_outcome = open_pool(&corrupt, true).await.unwrap();
        let recovery = corrupt_outcome.recovery.unwrap();
        assert_eq!(recovery.reason, "corrupt");
        assert!(
            recovery
                .quarantine_files
                .iter()
                .any(|name| name.contains("corrupt-routines.db.corrupt-"))
        );
        assert_eq!(
            schema_status(&corrupt_outcome.pool).await.unwrap(),
            SchemaStatus::Current
        );
    }

    #[tokio::test]
    async fn routines_schema_owns_operational_tables_without_authority() {
        let temp = tempfile::tempdir().unwrap();
        let outcome = open_pool(&temp.path().join("routines.db"), false)
            .await
            .unwrap();
        let tables = sqlx::query_scalar::<_, String>(
            "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
        )
        .fetch_all(&outcome.pool)
        .await
        .unwrap();

        assert!(tables.contains(&"routine_definitions".to_string()));
        assert!(tables.contains(&"routine_observation_baseline".to_string()));
        assert!(tables.contains(&"routine_runs".to_string()));
        assert!(tables.contains(&"routine_event_queue".to_string()));
        assert!(!tables.contains(&"routine_automatic_authority".to_string()));
    }
}
