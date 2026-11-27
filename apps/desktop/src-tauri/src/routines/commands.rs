use std::path::Path;
use std::sync::Arc;
use svode_runtime::routines::RoutineOperations;
use tauri::{AppHandle, Manager};

#[cfg(test)]
use super::dispatch::{EventDispatchPreflight, event_dispatch_preflight};
use super::host::RoutineMutationRuntime;
use super::{RoutineAcpLaunches, RoutineStoreState, dispatch};
use crate::AppError;
use crate::git::GitState;
use crate::git::access::{RepositoryAccessState, access_store_path};
use crate::index::IndexState;
use crate::runtime::LocalRuntime;
use crate::terminal::TerminalManager;
use svode_core::routines::authority;
use svode_core::routines::model::{
    ResolvedRoutineOwner, RoutineAutomaticConsent, RoutineCatalogSnapshot, RoutineDefinition,
    RoutineLaunchLink, RoutineManualDispatchResult, RoutineMutationResult, RoutineOwnerInputKind,
};
#[cfg(test)]
use svode_core::routines::operational::QueuedRoutineEvent;
#[cfg(test)]
use svode_core::routines::parser;
use svode_core::routines::service::{
    self, ManagedRoutineMutationResult, RoutineMutationContext, RoutineMutationIntent,
    RoutineMutationOrigin, RoutineMutationPolicyContext, RoutineNamingIntent,
    RoutineValidationIntent,
};

#[derive(Debug)]
struct RoutineOwnerInput {
    project_path: String,
    space_path: String,
    space_id: String,
    owner_path: String,
    owner_kind: RoutineOwnerInputKind,
}

impl RoutineOwnerInput {
    fn resolve(self) -> Result<ResolvedRoutineOwner, AppError> {
        Ok(service::resolve_owner(
            Path::new(&self.project_path),
            Path::new(&self.space_path),
            &self.space_id,
            &self.owner_path,
            self.owner_kind,
        )?)
    }
}

impl RoutineOperations for LocalRuntime<'_> {
    async fn routines_list(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
    ) -> Result<RoutineCatalogSnapshot, AppError> {
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        let acp_launches = self.app.state::<RoutineAcpLaunches>();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        let live_evidence = acp_launches.live_evidence();
        Ok(service::read_catalog(
            routine_stores.core(),
            &index_state.core,
            &live_evidence,
            &owner,
        )
        .await?)
    }

    async fn routines_refresh(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
    ) -> Result<RoutineCatalogSnapshot, AppError> {
        self.routines_list(project_path, space_path, space_id, owner_path, owner_kind)
            .await
    }

    async fn routines_resolve_launches(
        &self,
        project_path: String,
        launch_ids: Vec<String>,
        session_ids: Vec<String>,
    ) -> Result<Vec<RoutineLaunchLink>, AppError> {
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        Ok(service::resolve_launches(
            routine_stores.core(),
            &index_state.core,
            Path::new(&project_path),
            &launch_ids,
            &session_ids,
        )
        .await?)
    }

    async fn routines_get_automatic_consent(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
    ) -> Result<RoutineAutomaticConsent, AppError> {
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        Ok(RoutineAutomaticConsent {
            enabled: service::read_automatic_authority(
                routine_stores.core(),
                &index_state.core,
                &owner,
            )
            .await?,
            storage_reset_pending: authority::recovery_required(&owner.space_path)?,
        })
    }

    async fn routines_set_automatic_consent(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        enabled: bool,
    ) -> Result<RoutineAutomaticConsent, AppError> {
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        routine_stores
            .get_or_create_for_index(&index_state, &owner.index_key)
            .await?;
        Ok(RoutineAutomaticConsent {
            enabled: authority::set_key(&owner.space_path, &owner.identity(), enabled)?,
            storage_reset_pending: authority::recovery_required(&owner.space_path)?,
        })
    }

    async fn routines_acknowledge_storage_recovery(
        &self,
        space_path: String,
    ) -> Result<(), AppError> {
        Ok(authority::acknowledge_recovery(Path::new(&space_path))?)
    }

    async fn routines_create(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        definition: RoutineDefinition,
    ) -> Result<RoutineMutationResult, AppError> {
        let app = self.app;
        let git_state = self.app.state::<GitState>();
        let access_state = self.app.state::<RepositoryAccessState>();
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        let acp_launches = self.app.state::<RoutineAcpLaunches>();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        let definition = match service::normalize_create_candidate(definition) {
            Ok(definition) => definition,
            Err(message) => return Ok(RoutineMutationResult::Blocked { message }),
        };
        let access_store_path = access_store_path(app)?;
        let live_evidence = acp_launches.live_evidence();
        let host = RoutineMutationRuntime::new(&git_state, &access_state, &access_store_path);
        let context = RoutineMutationContext {
            repositories: git_state.repository(),
            routine_stores: routine_stores.core(),
            index_state: &index_state.core,
            live_evidence: &live_evidence,
        };
        let result = service::create_managed(
            owner.clone(),
            definition,
            RoutineMutationIntent {
                validation: RoutineValidationIntent::CompleteDefinition,
                naming: RoutineNamingIntent::MaterializeCanonicalFilename,
            },
            desktop_policy_context(),
            &context,
            &host,
        )
        .await?;
        emit_applied_invalidation(app, &owner, &result);
        Ok(desktop_mutation_result(result))
    }

    async fn routines_update(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        routine_id: String,
        expected_fingerprint: String,
        materialize_filename: bool,
        definition: RoutineDefinition,
    ) -> Result<RoutineMutationResult, AppError> {
        let app = self.app;
        let git_state = self.app.state::<GitState>();
        let access_state = self.app.state::<RepositoryAccessState>();
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        let acp_launches = self.app.state::<RoutineAcpLaunches>();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        let access_store_path = access_store_path(app)?;
        let live_evidence = acp_launches.live_evidence();
        let host = RoutineMutationRuntime::new(&git_state, &access_state, &access_store_path);
        let context = RoutineMutationContext {
            repositories: git_state.repository(),
            routine_stores: routine_stores.core(),
            index_state: &index_state.core,
            live_evidence: &live_evidence,
        };
        let result = service::update_managed(
            owner.clone(),
            routine_id,
            expected_fingerprint,
            definition,
            RoutineMutationIntent {
                validation: RoutineValidationIntent::IntermediateEdit,
                naming: if materialize_filename {
                    RoutineNamingIntent::MaterializeCanonicalFilename
                } else {
                    RoutineNamingIntent::PreserveCurrentFilename
                },
            },
            desktop_policy_context(),
            &context,
            &host,
        )
        .await?;
        emit_applied_invalidation(app, &owner, &result);
        Ok(desktop_mutation_result(result))
    }

    async fn routines_delete(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        routine_id: String,
        expected_fingerprint: String,
    ) -> Result<RoutineMutationResult, AppError> {
        let app = self.app;
        let git_state = self.app.state::<GitState>();
        let access_state = self.app.state::<RepositoryAccessState>();
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        let acp_launches = self.app.state::<RoutineAcpLaunches>();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        let access_store_path = access_store_path(app)?;
        let live_evidence = acp_launches.live_evidence();
        let host = RoutineMutationRuntime::new(&git_state, &access_state, &access_store_path);
        let context = RoutineMutationContext {
            repositories: git_state.repository(),
            routine_stores: routine_stores.core(),
            index_state: &index_state.core,
            live_evidence: &live_evidence,
        };
        let result = service::delete_managed(
            owner.clone(),
            routine_id,
            expected_fingerprint,
            &context,
            &host,
        )
        .await?;
        emit_applied_invalidation(app, &owner, &result);
        Ok(desktop_mutation_result(result))
    }

    async fn routines_dispatch_manual(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        routine_id: String,
    ) -> Result<RoutineManualDispatchResult, AppError> {
        let app = self.app;
        let git_state = self.app.state::<GitState>();
        let access_state = self.app.state::<RepositoryAccessState>();
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        let terminal_manager = self.app.state::<TerminalManager>();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        dispatch::dispatch_explicit(
            app,
            owner,
            routine_id,
            None,
            &git_state,
            &access_state,
            &routine_stores,
            &index_state,
            &terminal_manager,
        )
        .await
        .map(RoutineManualDispatchResult::from_dispatch)
    }
}

fn desktop_policy_context() -> RoutineMutationPolicyContext {
    RoutineMutationPolicyContext {
        origin: RoutineMutationOrigin::User,
        automatic_execution_acknowledged: true,
    }
}

fn emit_applied_invalidation(
    app: &AppHandle,
    owner: &ResolvedRoutineOwner,
    result: &ManagedRoutineMutationResult,
) {
    if matches!(result, ManagedRoutineMutationResult::Applied { .. }) {
        super::emit_owner_invalidation(app, owner);
    }
}

fn desktop_mutation_result(result: ManagedRoutineMutationResult) -> RoutineMutationResult {
    match result {
        ManagedRoutineMutationResult::Applied {
            routine_id,
            snapshot,
            changed_paths,
            warnings,
        } => RoutineMutationResult::Applied {
            routine_id,
            snapshot,
            changed_paths,
            warnings,
        },
        ManagedRoutineMutationResult::Conflict {
            current_fingerprint,
        } => RoutineMutationResult::Stale {
            current_fingerprint,
        },
        ManagedRoutineMutationResult::NameConflict { conflict } => {
            RoutineMutationResult::NameConflict { conflict }
        }
        ManagedRoutineMutationResult::Blocked { message, .. } => {
            RoutineMutationResult::Blocked { message }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;

    use crate::space::config::write_space_config;
    use crate::space::types::{SpaceConfig, SpaceRef};

    fn space_config(name: &str, spaces: Option<Vec<SpaceRef>>) -> SpaceConfig {
        SpaceConfig {
            name: name.into(),
            description: String::new(),
            icon: "folder".into(),
            spaces,
            agent: None,
            defaults: None,
            git: None,
            assets: None,
            tree: None,
            extensions: Default::default(),
        }
    }

    use svode_core::routines::model::{CollectionEvent, RoutineAction, RoutineTrigger};

    #[tokio::test]
    async fn event_property_preflight_carries_the_exact_mutation_plan() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        let collection = project.join("tasks");
        fs::create_dir_all(&collection).unwrap();
        write_space_config(project, &space_config("Project", None)).unwrap();
        fs::write(
            collection.join("schema.yaml"),
            "columns:\n  - { name: reviewed, type: boolean }\nviews: []\n",
        )
        .unwrap();
        fs::write(
            collection.join("item.md"),
            "---\ntitle: Item\nreviewed: false\n---\n",
        )
        .unwrap();
        let owner = service::resolve_owner(
            project,
            project,
            "root-id",
            "tasks",
            RoutineOwnerInputKind::CollectionDirectory,
        )
        .unwrap();
        let definition = RoutineDefinition {
            name: Some("Review item".into()),
            description: None,
            enabled: Some(true),
            trigger: RoutineTrigger::Event {
                event: CollectionEvent::FieldChanged,
                match_: Some(svode_core::routines::model::EventMatch {
                    field: "reviewed".into(),
                    from: Some(serde_json::Value::Bool(false)),
                    to: Some(serde_json::Value::Bool(true)),
                }),
            },
            action: RoutineAction::UpdateProperties {
                target: svode_core::routines::model::RoutineActionTarget::TriggerItem,
                set: BTreeMap::from([("reviewed".into(), serde_json::Value::Bool(true))]),
            },
            body: String::new(),
        };
        fs::create_dir_all(owner.routines_dir()).unwrap();
        fs::write(
            owner.routines_dir().join("review-item.md"),
            parser::serialize_definition(&definition, "01arz3ndektsv4rrffq69g5fav").unwrap(),
        )
        .unwrap();
        let routine = parser::discover_owner(&owner).routines.remove(0);
        let snapshot = svode_core::routines::observation::IndexedItemSnapshot {
            repository_path: project.to_string_lossy().into_owned(),
            collection_path: "tasks".into(),
            item_path: "tasks/item.md".into(),
            title: "Item".into(),
            fields: BTreeMap::from([("reviewed".into(), serde_json::Value::Bool(false))]),
            created: "2026-08-08T00:00:00Z".into(),
            updated: "2026-08-08T00:00:00Z".into(),
        };
        let payload = svode_core::routines::observation::CollectionEventPayload {
            repository_path: snapshot.repository_path.clone(),
            collection_path: snapshot.collection_path.clone(),
            item_path: snapshot.item_path.clone(),
            event_type: CollectionEvent::FieldChanged.as_str().into(),
            property_key: Some("reviewed".into()),
            old_value: Some(serde_json::Value::Bool(false)),
            new_value: Some(serde_json::Value::Bool(true)),
            old_item: Some(snapshot.clone()),
            new_item: Some(snapshot),
            observed_at: "2026-08-08T00:00:01Z".into(),
            source_kind: "watcher".into(),
            origin: None,
            routine_run_id: None,
            lineage_depth: 0,
            execution_run_id: None,
        };
        let event = QueuedRoutineEvent {
            queue_key: "queue".into(),
            event_key: "event".into(),
            owner_path: "tasks".into(),
            routine_id: routine.routine_id.expect("valid routine identity"),
            definition_fingerprint: routine.execution_fingerprint,
            payload_json: serde_json::to_string(&payload).unwrap(),
        };

        let Some(EventDispatchPreflight::UpdateProperties { mutation_paths }) =
            event_dispatch_preflight(
                &crate::agent_setup::AgentSetupState::new(
                    &temp.path().join("data"),
                    temp.path().join("config"),
                ),
                &owner,
                &event,
            )
            .await
        else {
            panic!("expected update_properties preflight");
        };
        assert_eq!(
            mutation_paths,
            vec![collection.join("item.md").canonicalize().unwrap()]
        );
    }
}
