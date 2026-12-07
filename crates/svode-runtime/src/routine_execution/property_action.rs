//! Prepared local execution of one durably admitted Collection event action.
//! No scheduler, caller dispatch, process scope or recovery writer is added.

use std::path::PathBuf;

use chrono::Utc;
use sqlx::SqlitePool;
use svode_core::{
    collections::engine::{ItemFieldBatchIntent, resolve_collection_schema_result},
    git::access::{RepositoryAccessBlocker, RepositoryAccessRefusal},
    index::IndexKey,
    page::{
        PageError,
        dates::GitDateExecutor,
        ensure_path_in_space,
        fields::{PageFieldUpdate, update_for_routine},
        identity::resolve_markdown_identity_for_path,
        nonce::WriteNonceRegistry,
        resolve_page_target,
        write::PageRuntime,
    },
    routines::{
        RoutineStoreError,
        automatic_admission::{
            AdmittedPropertyAction, PermittedPropertyAction, fail_admitted_property_action,
            permit_admitted_property_action, read_admitted_property_action,
            settle_permitted_property_action, verify_permitted_property_action,
        },
        model::{
            CollectionEvent, RoutineAction, RoutineExecutionOwner, RoutineExecutionTrigger,
            RoutineOwnerInputKind, RoutineRunTerminalStatus,
        },
        operational::RoutineRunChangeResult,
        service::resolve_owner,
    },
    runtime::identity::RuntimeIdentity,
};

use crate::{
    error::AppError,
    identity::{ProjectAddress, RuntimeHost},
    local::{LocalOwner, ProjectLease},
    project_runtime::ProjectRuntime,
};

#[derive(Debug, thiserror::Error)]
pub enum PropertyActionError {
    #[error("The admitted Routine property action or its current source is unavailable")]
    Unavailable,
    #[error("The Routine property action outcome could not be durably settled")]
    SettlementUnconfirmed,
    #[error(transparent)]
    Store(#[from] RoutineStoreError),
    #[error(transparent)]
    Mutation(#[from] AppError),
}

impl From<PageError> for PropertyActionError {
    fn from(error: PageError) -> Self {
        Self::Mutation(error.into())
    }
}

impl RepositoryAccessRefusal for PropertyActionError {
    fn access_blockers(&self) -> Option<&[RepositoryAccessBlocker]> {
        match self {
            Self::Mutation(error) => error.access_blockers(),
            _ => None,
        }
    }
}

#[derive(PartialEq, Eq)]
struct PropertySpace {
    project: PathBuf,
    space: PathBuf,
    space_id: String,
    key: IndexKey,
    physical: [String; 4],
}

#[derive(PartialEq, Eq)]
struct LiveEntry {
    path: String,
    owner_key: String,
}

struct AcceptingSource<'a> {
    host: &'a RuntimeHost,
    owner: &'a LocalOwner,
    lease: &'a ProjectLease,
    runtime: &'a ProjectRuntime,
    address: &'a ProjectAddress,
    space_id: Option<&'a str>,
}

impl AcceptingSource<'_> {
    fn execution_owner(&self) -> RoutineExecutionOwner {
        RoutineExecutionOwner {
            machine_id: self.host.identity().machine.id,
            instance_id: self.host.identity().instance_id,
        }
    }

    fn observe_space(&self) -> Result<PropertySpace, PropertyActionError> {
        let unavailable = |_| PropertyActionError::Unavailable;
        let (machine, account) =
            RuntimeIdentity::read_local(self.host.config_dir()).map_err(unavailable)?;
        if machine.id != self.host.identity().machine.id || account != self.host.identity().owner()
        {
            return Err(PropertyActionError::Unavailable);
        }
        let target = self
            .host
            .resolve_space(self.address, self.space_id)
            .map_err(|_| PropertyActionError::Unavailable)?;
        let space_id = target.space_id.as_deref().unwrap_or("root");
        let source = resolve_owner(
            &target.project_path,
            &target.space_path,
            space_id,
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .map_err(|_| PropertyActionError::Unavailable)?;
        if !self.runtime.routines().is_protected()
            || !self
                .runtime
                .owns_project_lease(&source.project_path, self.lease)
        {
            return Err(PropertyActionError::Unavailable);
        }
        let physical = self
            .owner
            .physical_project_keys(
                self.host,
                self.lease,
                &source.project_path,
                &source.space_path,
            )
            .map_err(|_| PropertyActionError::Unavailable)?;
        Ok(PropertySpace {
            project: source.project_path,
            space: source.space_path,
            space_id: space_id.to_owned(),
            key: source.index_key,
            physical,
        })
    }

    async fn checked_pool(
        &self,
        expected: &PropertySpace,
    ) -> Result<SqlitePool, PropertyActionError> {
        if self.observe_space()? != *expected {
            return Err(PropertyActionError::Unavailable);
        }
        let pool = self
            .runtime
            .routines()
            .reopen_current_verified(&expected.key, &expected.space)
            .await?;
        if self.observe_space()? != *expected {
            return Err(PropertyActionError::Unavailable);
        }
        Ok(pool)
    }

    fn belongs(&self, space: &PropertySpace, action: &AdmittedPropertyAction) -> bool {
        action.record().admission.as_ref().is_some_and(|admission| {
            admission.project_id == self.address.project_id
                && admission.owner.space_id == space.space_id
                && admission.runtime == self.execution_owner()
                && admission.initiator.participant_id()
                    == self.host.identity().owner().participant_id
                && std::path::Path::new(&action.event().repository_path).is_absolute()
                && std::path::Path::new(&action.event().repository_path)
                    .canonicalize()
                    .is_ok_and(|repository| repository == space.space)
        })
    }

    async fn live_entry(
        &self,
        space: &PropertySpace,
        action: &AdmittedPropertyAction,
    ) -> Result<LiveEntry, AppError> {
        let refused = || {
            AppError::General(
                "The admitted Routine requires its live Collection trigger entry".into(),
            )
        };
        let admission = action.record().admission.as_ref().ok_or_else(refused)?;
        let RoutineExecutionTrigger::Event { event, entry_path } = &admission.trigger else {
            return Err(refused());
        };
        if *event == CollectionEvent::ItemDeleted || action.event().new_item.is_none() {
            return Err(refused());
        }
        let RoutineAction::UpdateProperties { set, .. } = &action.definition().action else {
            return Err(refused());
        };
        if set.is_empty() {
            return Err(refused());
        }
        let owner = resolve_owner(
            &space.project,
            &space.space,
            &space.space_id,
            &admission.owner.owner_path,
            RoutineOwnerInputKind::CollectionDirectory,
        )?;
        if owner.descriptor != admission.owner || owner.index_key != space.key {
            return Err(refused());
        }
        ensure_path_in_space(&space.space, entry_path)?;
        let target = resolve_page_target(&space.space, entry_path)
            .map_err(|error| AppError::General(error.to_string()))?;
        // The event uses the index's disk-relative path. Do not retarget
        // it through a replacement alias into an unrelated entry.
        if target.path != entry_path.replace('\\', "/")
            || !target.absolute.starts_with(&owner.owner_root)
            || !resolve_markdown_identity_for_path(&space.space, &target.path, false)
                .map_err(|error| AppError::General(error.to_string()))?
                .is_collection_item()
        {
            return Err(refused());
        }
        let (_, collection) = resolve_collection_schema_result(
            space.space.to_str().ok_or_else(refused)?,
            &target.path,
        )?
        .ok_or_else(refused)?;
        if collection.to_string_lossy().replace('\\', "/") != owner.descriptor.owner_path
            || space.space.join(collection).canonicalize()? != owner.owner_root
        {
            return Err(refused());
        }
        // Use the existing scoped index/observation owner; an absent or
        // retargeted registered child cache is not a new writer to invent.
        let index_dir = self.runtime.index().dir_for_key(&space.key).await?;
        if index_dir.canonicalize()? != space.space {
            return Err(refused());
        }
        let owner_key =
            LocalOwner::physical_directory_key(&owner.owner_root).map_err(|_| refused())?;
        Ok(LiveEntry {
            path: target.path,
            owner_key,
        })
    }

    async fn verify_before_mutation(
        &self,
        space: &PropertySpace,
        live: &LiveEntry,
        permit: &PermittedPropertyAction,
    ) -> Result<(), PropertyActionError> {
        let pool = self.checked_pool(space).await?;
        if !verify_permitted_property_action(&pool, permit, self.execution_owner()).await?
            || self
                .live_entry(space, permit.action())
                .await
                .map_err(|_| PropertyActionError::Unavailable)?
                != *live
        {
            return Err(PropertyActionError::Unavailable);
        }
        Ok(())
    }

    async fn fail_before_action(
        &self,
        space: &PropertySpace,
        action: AdmittedPropertyAction,
        detail: &str,
    ) -> Result<RoutineRunTerminalStatus, PropertyActionError> {
        let pool = self.checked_pool(space).await?;
        require_settlement(
            fail_admitted_property_action(
                &pool,
                action,
                self.execution_owner(),
                Utc::now(),
                detail,
            )
            .await?,
        )?;
        Ok(RoutineRunTerminalStatus::Failed)
    }
}

fn require_settlement(result: RoutineRunChangeResult) -> Result<(), PropertyActionError> {
    if result == RoutineRunChangeResult::Applied {
        Ok(())
    } else {
        Err(PropertyActionError::SettlementUnconfirmed)
    }
}

/// Execute the exact accepted Runtime event action in the host's existing
/// verified operational store. The address and run id are store locators;
/// mutation data and Collection target come only from its durable admission.
/// The authorizer receives the existing Page plan's entire touched-set.
pub async fn execute_admitted_property_action<E, F, Fut>(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    runtime: &ProjectRuntime,
    project: &ProjectAddress,
    space_id: Option<&str>,
    run_id: &str,
    nonces: &WriteNonceRegistry,
    git_dates: Option<&E>,
    authorize: F,
) -> Result<RoutineRunTerminalStatus, PropertyActionError>
where
    E: GitDateExecutor,
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
{
    let source = AcceptingSource {
        host,
        owner,
        lease,
        runtime,
        address: project,
        space_id,
    };
    let space = source.observe_space()?;
    let pool = source.checked_pool(&space).await?;
    let action = read_admitted_property_action(&pool, run_id, source.execution_owner())
        .await?
        .filter(|action| source.belongs(&space, action))
        .ok_or(PropertyActionError::Unavailable)?;
    let live = match source.live_entry(&space, &action).await {
        Ok(live) => live,
        Err(error) => {
            return source
                .fail_before_action(&space, action, &error.to_string())
                .await;
        }
    };
    // A new physical observation before the single, committed permit.
    let pool = source.checked_pool(&space).await?;
    if source
        .live_entry(&space, &action)
        .await
        .map_err(|_| PropertyActionError::Unavailable)?
        != live
    {
        return Err(PropertyActionError::Unavailable);
    }
    let permit = permit_admitted_property_action(&pool, action, source.execution_owner())
        .await?
        .ok_or(PropertyActionError::Unavailable)?;
    // Only our successful one-use permit allows entry into the Page owner;
    // a committed-but-lost response cannot be reconstructed by a retry.
    source
        .verify_before_mutation(&space, &live, &permit)
        .await?;
    let RoutineAction::UpdateProperties { set, .. } = &permit.action().definition().action else {
        return Err(PropertyActionError::Unavailable);
    };
    let project_path = space
        .project
        .to_str()
        .ok_or(PropertyActionError::Unavailable)?;
    let space_path = space
        .space
        .to_str()
        .ok_or(PropertyActionError::Unavailable)?;
    let mutation = update_for_routine(
        PageFieldUpdate {
            space: space_path,
            path: &live.path,
            project: Some(project_path),
            values: set,
            intent: ItemFieldBatchIntent::Routine,
        },
        PageRuntime {
            index: runtime.index(),
            updates: runtime.index_updates(),
            nonces,
            git_dates,
        },
        run_id,
        |paths| {
            let (source, space, live, permit, authorize) =
                (&source, &space, &live, &permit, &authorize);
            async move {
                source.verify_before_mutation(space, live, permit).await?;
                let authorized = authorize(paths)
                    .await
                    .map_err(PropertyActionError::Mutation)?;
                // The host may have awaited authorization. Recheck the
                // actual source and committed permit at the Page write cut.
                source.verify_before_mutation(space, live, permit).await?;
                Ok::<_, PropertyActionError>(authorized)
            }
        },
    )
    .await;
    let (status, failure) = match mutation {
        Ok(_) => (RoutineRunTerminalStatus::Done, None),
        Err(PropertyActionError::Mutation(error)) => {
            (RoutineRunTerminalStatus::Failed, Some(error.to_string()))
        }
        Err(unknown) => return Err(unknown),
    };
    // Do not settle a replacement/unknown store on the strength of a
    // previous success or failure. No mutation is retried in either case.
    let pool = source.checked_pool(&space).await?;
    let outcome = match failure.as_deref() {
        None => Ok(()),
        Some(error) => Err(error),
    };
    require_settlement(
        settle_permitted_property_action(
            &pool,
            permit,
            source.execution_owner(),
            Utc::now(),
            outcome,
        )
        .await?,
    )?;
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{collections::BTreeMap, fs, path::Path, sync::Mutex};
    use svode_core::{
        git::cli::GitCli,
        index::update::publish_path_with_origin,
        project::registry,
        routines::{
            automatic_admission::{
                AutomaticAdmission, AutomaticAdmitResult, AutomaticCoordination,
                admit_local_automatic, permit_automatic_action,
            },
            model::{
                CollectionEventOrigin, CollectionEventSourceKind, EventMatch, ResolvedRoutineOwner,
                RoutineActionTarget, RoutineDefinition, RoutineExecutionAgent, RoutineItem,
                RoutineOwnerDescriptor, RoutineOwnerKind, RoutineRunAdmission, RoutineRunInitiator,
                RoutineRunReasonCode, RoutineTrigger,
            },
            observation::{CollectionEventPayload, read_snapshot},
            operational::{
                DefinitionRow, NewAdmittedRoutineRun, read_run_by_id, replace_owner_snapshot,
            },
            parser::execution_fingerprint,
        },
    };

    struct NoEffects;
    impl crate::project_runtime::ProjectHost for NoEffects {
        async fn repair_project(&self, _: &Path) {}
        async fn repair_scope(&self, _: &Path, _: &Path) {}
        async fn release_index_keys(&self, _: Vec<IndexKey>) {}
        async fn space_unready(&self, _: IndexKey) {}
        fn publish(&self, _: crate::signals::ProjectSignal) {}
        fn commit_creations(&self, _: &Path) {}
    }

    struct Fixture {
        _root: tempfile::TempDir,
        project: PathBuf,
        host: RuntimeHost,
        owner: LocalOwner,
        claim: ProjectLease,
        runtime: ProjectRuntime,
        address: ProjectAddress,
        pool: SqlitePool,
        nonces: WriteNonceRegistry,
    }

    impl Fixture {
        async fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let project = root.path().join("project");
            fs::create_dir_all(project.join(".svode")).unwrap();
            fs::write(project.join(".svode/config.json"), r#"{"name":"Project"}"#).unwrap();
            // A real local Git repository, never a user project or network.
            assert!(
                std::process::Command::new("git")
                    .arg("init")
                    .arg("-q")
                    .arg(&project)
                    .status()
                    .unwrap()
                    .success()
            );
            fs::create_dir(project.join("tasks")).unwrap();
            fs::create_dir(project.join("people")).unwrap();
            fs::write(project.join("tasks/schema.yaml"),
                "columns:\n  - name: Person\n    type: relation\n    relation: people\n    limit: one\n    two_way: Tasks\n  - { name: completed_at, type: date }\n  - { name: note, type: text }\n  - { name: reviewed, type: boolean }\nviews: []\n").unwrap();
            fs::write(project.join("people/schema.yaml"),
                "columns:\n  - name: Tasks\n    type: relation\n    relation: tasks\n    two_way: Person\nviews: []\n").unwrap();
            fs::write(
                project.join("tasks/Item.md"),
                "---\ntitle: Item\nnote: old\nreviewed: false\n---\nBody\n",
            )
            .unwrap();
            fs::write(
                project.join("people/Person.md"),
                "---\ntitle: Person\n---\nPerson\n",
            )
            .unwrap();
            let project = project.canonicalize().unwrap();
            let config = root.path().join("config");
            let host = RuntimeHost::open(&config).unwrap();
            let id = registry::register(&config, &project).unwrap();
            let address = host.local_project_address(id);
            let owner = LocalOwner::elect_for_test(&host).unwrap();
            let claim = owner.claim_project(&project).unwrap();
            let runtime = ProjectRuntime::prepared_routines();
            runtime
                .open_claimed_project(&NoEffects, &project, claim.clone())
                .await
                .unwrap();
            runtime.await_index_tasks().await;
            let key = IndexKey::Root(project.clone());
            let pool = runtime
                .routines()
                .reopen_current_verified(&key, &project)
                .await
                .unwrap();
            for collection in ["tasks", "people"] {
                svode_core::routines::authority::set_key(
                    &project,
                    &ResolvedRoutineOwner::indexed_collection_identity(&key, collection),
                    true,
                )
                .unwrap();
            }
            Self {
                _root: root,
                project,
                host,
                owner,
                claim,
                runtime,
                address,
                pool,
                nonces: WriteNonceRegistry::new(),
            }
        }

        fn writer(&self) -> RoutineExecutionOwner {
            RoutineExecutionOwner {
                machine_id: self.host.identity().machine.id,
                instance_id: self.host.identity().instance_id,
            }
        }

        async fn admit(&self, fields: BTreeMap<String, Value>, event: CollectionEvent) {
            let definition = RoutineDefinition {
                name: Some("Property action".into()),
                description: None,
                enabled: Some(true),
                trigger: RoutineTrigger::Event {
                    event,
                    match_: None,
                },
                action: RoutineAction::UpdateProperties {
                    target: RoutineActionTarget::TriggerItem,
                    set: fields,
                },
                body: String::new(),
            };
            let fingerprint = execution_fingerprint(&definition);
            let mut transaction = self.pool.begin().await.unwrap();
            let item = read_snapshot(&mut transaction, "tasks/Item.md")
                .await
                .unwrap()
                .expect("actual baseline item");
            let now = Utc::now();
            let payload = CollectionEventPayload {
                repository_path: item.repository_path.clone(),
                collection_path: item.collection_path.clone(),
                item_path: item.item_path.clone(),
                event_type: event.as_str().into(),
                property_key: None,
                old_value: None,
                new_value: None,
                old_item: (event == CollectionEvent::ItemDeleted).then_some(item.clone()),
                new_item: (event != CollectionEvent::ItemDeleted).then_some(item),
                observed_at: now.to_rfc3339(),
                source_kind: "managed".into(),
                origin: Some("managed".into()),
                routine_run_id: None,
                lineage_depth: 0,
                execution_run_id: None,
            };
            sqlx::query("INSERT INTO routine_event_queue (queue_key,event_key,owner_path,routine_id,definition_fingerprint,event_type,entry_path,payload_json,observed_at,state) VALUES ('queue','event','tasks','executing',?,?, 'tasks/Item.md',?,?, 'pending')")
                .bind(&fingerprint).bind(event.as_str()).bind(serde_json::to_string(&payload).unwrap())
                .bind(now.to_rfc3339()).execute(&mut *transaction).await.unwrap();
            transaction.commit().await.unwrap();
            let admission = RoutineRunAdmission {
                project_id: self.address.project_id.clone(),
                owner: RoutineOwnerDescriptor {
                    kind: RoutineOwnerKind::Collection,
                    space_id: "root".into(),
                    owner_path: "tasks".into(),
                },
                executor: RoutineExecutionAgent::Runtime,
                trigger: RoutineExecutionTrigger::Event {
                    event,
                    entry_path: "tasks/Item.md".into(),
                },
                initiator: RoutineRunInitiator::Automatic {
                    participant_id: self.host.identity().owner().participant_id,
                },
                runtime: self.writer(),
                boot_witness: None,
                execution_scope_id: None,
            };
            let request = AutomaticAdmission::new(
                "fixture-repo",
                AutomaticCoordination::Event {
                    queue_key: "queue".into(),
                    event_key: "event".into(),
                },
                NewAdmittedRoutineRun {
                    routine_run_id: "run",
                    routine_id: "executing",
                    definition_fingerprint: &fingerprint,
                    definition: &definition,
                    admission: &admission,
                    operation_key: None,
                    launch_id: None,
                    accepted_at: now,
                },
            )
            .unwrap();
            assert!(matches!(
                admit_local_automatic(&self.pool, &request, now + chrono::Duration::minutes(1))
                    .await
                    .unwrap(),
                AutomaticAdmitResult::Admitted(_)
            ));
        }

        async fn observe_next_event(&self, collection: &str, routine_id: &str, field: &str) {
            let definition = RoutineDefinition {
                name: Some("Observer".into()),
                description: None,
                enabled: Some(true),
                trigger: RoutineTrigger::Event {
                    event: CollectionEvent::FieldChanged,
                    match_: Some(EventMatch {
                        field: field.into(),
                        from: None,
                        to: None,
                    }),
                },
                action: RoutineAction::RunAgent {
                    executor: "actor".into(),
                },
                body: "Observe".into(),
            };
            let fingerprint = execution_fingerprint(&definition);
            let row = RoutineItem {
                routine_id: Some(routine_id.into()),
                portable_id: None,
                filename: "Observer.md".into(),
                path: ".routines/Observer.md".into(),
                name: "Observer".into(),
                name_conflict: None,
                description: None,
                enabled: Some(true),
                trigger_type: None,
                trigger_summary: None,
                action_type: None,
                action_summary: None,
                executor: None,
                last_run_at: None,
                last_run_origin: None,
                next_run_at: None,
                last_run: None,
                fingerprint: fingerprint.clone(),
                execution_fingerprint: fingerprint.clone(),
                definition: Some(definition),
                diagnostics: vec![],
            };
            replace_owner_snapshot(
                &self.pool,
                collection,
                true,
                &Utc::now().to_rfc3339(),
                &[DefinitionRow {
                    routine_id: routine_id.into(),
                    fingerprint,
                    row_json: serde_json::to_string(&row).unwrap(),
                }],
            )
            .await
            .unwrap();
        }

        async fn execute<F, Fut>(
            &self,
            authorize: F,
        ) -> Result<RoutineRunTerminalStatus, PropertyActionError>
        where
            F: Fn(Vec<PathBuf>) -> Fut,
            Fut: std::future::Future<Output = Result<Vec<PathBuf>, AppError>>,
        {
            execute_admitted_property_action::<GitCli, _, _>(
                &self.host,
                &self.owner,
                &self.claim,
                &self.runtime,
                &self.address,
                None,
                "run",
                &self.nonces,
                None,
                authorize,
            )
            .await
        }

        async fn assert_history(
            &self,
            status: RoutineRunTerminalStatus,
            reason: Option<RoutineRunReasonCode>,
            queue: &str,
        ) {
            let record = read_run_by_id(&self.pool, "run").await.unwrap().unwrap();
            assert_eq!(record.terminal_status, Some(status));
            assert_eq!(record.reason_code, reason);
            assert_eq!(
                record.launch,
                svode_core::routines::model::RoutineRunLaunch::Runtime
            );
            assert!(
                record.source_session_id.is_none()
                    && record.agent_session_id.is_empty()
                    && record.first_prompt_at.is_none()
            );
            assert!(record.execution_scope.is_none());
            assert_eq!(
                sqlx::query_scalar::<_, String>(
                    "SELECT state FROM routine_event_queue WHERE queue_key='queue'"
                )
                .fetch_one(&self.pool)
                .await
                .unwrap(),
                queue
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM routine_runs")
                    .fetch_one(&self.pool)
                    .await
                    .unwrap(),
                1
            );
        }
    }

    fn fields() -> BTreeMap<String, Value> {
        [
            ("Person".into(), json!("Person.md")),
            ("completed_at".into(), json!("{{date}}")),
            ("note".into(), Value::Null),
            ("reviewed".into(), json!(true)),
        ]
        .into()
    }

    #[tokio::test]
    async fn actual_property_action_applies_once_and_publishes_exact_origin() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        fixture
            .observe_next_event("tasks", "observer", "reviewed")
            .await;
        fixture
            .observe_next_event("people", "inverse-observer", "Tasks")
            .await;
        let paths = Mutex::new(Vec::<PathBuf>::new());
        let result = fixture
            .execute(|authorized| {
                paths.lock().unwrap().extend(authorized.clone());
                std::future::ready(Ok(authorized))
            })
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Done);
        let touched = paths.into_inner().unwrap();
        assert!(
            touched.contains(&fixture.project.join("tasks/Item.md")),
            "{touched:?}"
        );
        assert!(
            touched.contains(&fixture.project.join("people/Person.md")),
            "{touched:?}"
        );
        let item = fs::read_to_string(fixture.project.join("tasks/Item.md")).unwrap();
        assert!(
            item.contains("reviewed: true")
                && !item.contains("note: old")
                && !item.contains("{{date}}")
                && item.contains(
                    &chrono::Local::now()
                        .date_naive()
                        .format("%Y-%m-%d")
                        .to_string()
                )
                && item.contains("Body"),
            "{item}"
        );
        let inverse = fs::read_to_string(fixture.project.join("people/Person.md")).unwrap();
        assert!(inverse.contains("Item.md"), "{inverse}");
        fixture
            .assert_history(RoutineRunTerminalStatus::Done, None, "completed")
            .await;

        let pending = sqlx::query_scalar::<_,String>("SELECT payload_json FROM routine_event_queue WHERE routine_id IN ('observer','inverse-observer') AND state='pending'").fetch_all(&fixture.pool).await.unwrap();
        assert_eq!(pending.len(), 2);
        for payload in pending {
            let payload: CollectionEventPayload = serde_json::from_str(&payload).unwrap();
            assert_eq!(payload.origin.as_deref(), Some("routine_update_properties"));
            assert_eq!(payload.routine_run_id.as_deref(), Some("run"));
            assert_eq!(payload.lineage_depth, 1);
        }
        // The actual main-source nonce is installed under publication, and
        // a watcher echo uses the same existing targeted observer. It
        // cannot queue the already directly observed change again.
        for path in ["tasks/Item.md", "people/Person.md"] {
            let metadata = fixture
                .nonces
                .take_metadata(&fixture.project.join(path))
                .unwrap();
            assert_eq!(metadata.origin, "routine_update_properties");
            assert_eq!(metadata.routine_run_id.as_deref(), Some("run"));
            publish_path_with_origin::<GitCli>(
                fixture.runtime.index(),
                fixture.runtime.index_updates(),
                None,
                &fixture.project,
                &fixture.project.join(path),
                CollectionEventOrigin {
                    source_kind: CollectionEventSourceKind::Managed,
                    origin: Some(metadata.origin),
                    routine_run_id: metadata.routine_run_id,
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM routine_event_queue WHERE routine_id IN ('observer','inverse-observer')"
            )
            .fetch_one(&fixture.pool)
            .await
            .unwrap(),
            2
        );
        assert!(
            fixture
                .execute(|_| std::future::ready(Err(AppError::General("must not dispatch".into()))))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(fixture.project.join("tasks/Item.md")).unwrap(),
            item
        );
        fixture
            .assert_history(RoutineRunTerminalStatus::Done, None, "completed")
            .await;
    }

    #[tokio::test]
    async fn actual_property_action_refusal_rolls_back_and_settles_failed() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        let item = fs::read(fixture.project.join("tasks/Item.md")).unwrap();
        let inverse = fs::read(fixture.project.join("people/Person.md")).unwrap();
        let result = fixture
            .execute(|paths| {
                assert!(paths.contains(&fixture.project.join("people/Person.md")));
                std::future::ready(Err(AppError::General("fixture refusal".into())))
            })
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Failed);
        fixture
            .assert_history(result, Some(RoutineRunReasonCode::ActionError), "failed")
            .await;
        assert_eq!(
            fs::read(fixture.project.join("tasks/Item.md")).unwrap(),
            item
        );
        assert_eq!(
            fs::read(fixture.project.join("people/Person.md")).unwrap(),
            inverse
        );
        assert!(
            fixture
                .nonces
                .take_metadata(&fixture.project.join("tasks/Item.md"))
                .is_none()
        );
        assert!(
            fixture
                .execute(|paths| std::future::ready(Ok(paths)))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn actual_property_action_never_recreates_lost_permit_or_deleted_entry() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        assert!(
            permit_automatic_action(&fixture.pool, "run", fixture.writer())
                .await
                .unwrap()
        );
        let before = fs::read(fixture.project.join("tasks/Item.md")).unwrap();
        assert!(
            fixture
                .execute(|_| std::future::ready(Err(AppError::General("must not dispatch".into()))))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(fixture.project.join("tasks/Item.md")).unwrap(),
            before
        );
        assert!(
            read_run_by_id(&fixture.pool, "run")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT state FROM routine_event_queue WHERE queue_key='queue'"
            )
            .fetch_one(&fixture.pool)
            .await
            .unwrap(),
            "active"
        );

        let deleted = Fixture::new().await;
        deleted.admit(fields(), CollectionEvent::ItemCreated).await;
        fs::remove_file(deleted.project.join("tasks/Item.md")).unwrap();
        let result = deleted
            .execute(|_| std::future::ready(Err(AppError::General("must not dispatch".into()))))
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Failed);
        deleted
            .assert_history(result, Some(RoutineRunReasonCode::DispatchFailed), "failed")
            .await;
        assert!(!deleted.project.join("tasks/Item.md").exists());

        let deleted_event = Fixture::new().await;
        deleted_event
            .admit(fields(), CollectionEvent::ItemDeleted)
            .await;
        let result = deleted_event
            .execute(|_| std::future::ready(Err(AppError::General("must not dispatch".into()))))
            .await
            .unwrap();
        assert_eq!(result, RoutineRunTerminalStatus::Failed);
        deleted_event
            .assert_history(result, Some(RoutineRunReasonCode::DispatchFailed), "failed")
            .await;
    }

    #[tokio::test]
    async fn actual_property_action_refuses_changed_event_and_unknown_post_permit_evidence() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        let expected = read_admitted_property_action(&fixture.pool, "run", fixture.writer())
            .await
            .unwrap()
            .unwrap();
        let original = sqlx::query_scalar::<_, String>(
            "SELECT payload_json FROM routine_event_queue WHERE queue_key='queue'",
        )
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        let changed = format!("{original} ");
        sqlx::query("UPDATE routine_event_queue SET payload_json=? WHERE queue_key='queue'")
            .bind(&changed)
            .execute(&fixture.pool)
            .await
            .unwrap();
        assert!(
            permit_admitted_property_action(&fixture.pool, expected, fixture.writer())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&fixture.pool)
            .await
            .unwrap(),
            "admitted"
        );
        sqlx::query("UPDATE routine_event_queue SET payload_json=? WHERE queue_key='queue'")
            .bind(&original)
            .execute(&fixture.pool)
            .await
            .unwrap();
        let before = fs::read(fixture.project.join("tasks/Item.md")).unwrap();
        let inverse = fs::read(fixture.project.join("people/Person.md")).unwrap();
        let result = fixture
            .execute(|paths| {
                let (pool, changed) = (&fixture.pool, &changed);
                async move {
                    // Authorization awaited while exact accepted evidence changed.
                    sqlx::query(
                        "UPDATE routine_event_queue SET payload_json=? WHERE queue_key='queue'",
                    )
                    .bind(changed)
                    .execute(pool)
                    .await
                    .unwrap();
                    Ok(paths)
                }
            })
            .await;
        assert!(result.is_err());
        assert_eq!(
            fs::read(fixture.project.join("tasks/Item.md")).unwrap(),
            before
        );
        assert_eq!(
            fs::read(fixture.project.join("people/Person.md")).unwrap(),
            inverse
        );
        assert!(
            read_run_by_id(&fixture.pool, "run")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&fixture.pool)
            .await
            .unwrap(),
            "action_permitted"
        );
        assert!(
            fixture
                .execute(|paths| std::future::ready(Ok(paths)))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn actual_property_action_rejects_foreign_claim_and_payload_repository() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        let other = Fixture::new().await;
        let before = fs::read(fixture.project.join("tasks/Item.md")).unwrap();
        let result = execute_admitted_property_action::<GitCli, _, _>(
            &fixture.host,
            &fixture.owner,
            &other.claim,
            &fixture.runtime,
            &fixture.address,
            None,
            "run",
            &fixture.nonces,
            None,
            |_| std::future::ready(Err(AppError::General("must not dispatch".into()))),
        )
        .await;
        assert!(result.is_err());
        let unowned = ProjectRuntime::prepared_routines();
        let result = execute_admitted_property_action::<GitCli, _, _>(
            &fixture.host,
            &fixture.owner,
            &fixture.claim,
            &unowned,
            &fixture.address,
            None,
            "run",
            &fixture.nonces,
            None,
            |_| std::future::ready(Err(AppError::General("must not dispatch".into()))),
        )
        .await;
        assert!(result.is_err());
        let raw = sqlx::query_scalar::<_, String>(
            "SELECT payload_json FROM routine_event_queue WHERE queue_key='queue'",
        )
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        let mut payload: CollectionEventPayload = serde_json::from_str(&raw).unwrap();
        payload.repository_path = other.project.to_string_lossy().into_owned();
        payload.new_item.as_mut().unwrap().repository_path = payload.repository_path.clone();
        sqlx::query("UPDATE routine_event_queue SET payload_json=? WHERE queue_key='queue'")
            .bind(serde_json::to_string(&payload).unwrap())
            .execute(&fixture.pool)
            .await
            .unwrap();
        assert!(
            fixture
                .execute(|_| std::future::ready(Err(AppError::General("must not dispatch".into()))))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(fixture.project.join("tasks/Item.md")).unwrap(),
            before
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&fixture.pool)
            .await
            .unwrap(),
            "admitted"
        );
    }

    #[tokio::test]
    async fn actual_property_action_competing_claims_dispatch_only_one_mutation() {
        let fixture = Fixture::new().await;
        fixture.admit(fields(), CollectionEvent::ItemCreated).await;
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let one = || {
            fixture.execute(|paths| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Ok(paths))
            })
        };
        let (a, b) = tokio::join!(one(), one());
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        fixture
            .assert_history(RoutineRunTerminalStatus::Done, None, "completed")
            .await;
    }
}
