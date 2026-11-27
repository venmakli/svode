use svode_core::routines::model::{
    RoutineAutomaticConsent, RoutineCatalogSnapshot, RoutineDefinition, RoutineLaunchLink,
    RoutineManualDispatchResult, RoutineMutationResult, RoutineOwnerInputKind,
};

use crate::{Address, error::AppError, registry::operations};

macro_rules! routine_space {
    ($args:ident) => {
        Address::Space {
            space: &$args.space_path,
            project: Some(&$args.project_path),
        }
    };
}

operations! {
    capability Routines;
    trait RoutineOperations {
        List => routines_list(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind)
          -> RoutineCatalogSnapshot, AppError; Space, Read; |p| routine_space!(p);
        Refresh => routines_refresh(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind)
          -> RoutineCatalogSnapshot, AppError; Space, Read; |p| routine_space!(p);
        ResolveLaunches => routines_resolve_launches(project_path: String, launch_ids: Vec<String>,
          session_ids: Vec<String>)
          -> Vec<RoutineLaunchLink>, AppError; Project, Read; |p| Address::Project(&p.project_path);
        GetAutomaticConsent => routines_get_automatic_consent(project_path: String,
          space_path: String, space_id: String, owner_path: String, owner_kind: RoutineOwnerInputKind)
          -> RoutineAutomaticConsent, AppError; Space, Read; |p| routine_space!(p);
        SetAutomaticConsent => routines_set_automatic_consent(project_path: String,
          space_path: String, space_id: String, owner_path: String, owner_kind: RoutineOwnerInputKind,
          enabled: bool)
          -> RoutineAutomaticConsent, AppError; Space, Change; |p| routine_space!(p);
        AcknowledgeStorageRecovery => routines_acknowledge_storage_recovery(space_path: String)
          -> (), AppError; Space, Change;
          |p| Address::Space { space: &p.space_path, project: None };
        Create => routines_create(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind, definition: RoutineDefinition)
          -> RoutineMutationResult, AppError; Space, Create; |p| routine_space!(p);
        Update => routines_update(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind, routine_id: String,
          expected_fingerprint: String, materialize_filename: bool, definition: RoutineDefinition)
          -> RoutineMutationResult, AppError; Space, Change; |p| routine_space!(p);
        Delete => routines_delete(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind, routine_id: String,
          expected_fingerprint: String)
          -> RoutineMutationResult, AppError; Space, Change; |p| routine_space!(p);
        DispatchManual => routines_dispatch_manual(project_path: String, space_path: String,
          space_id: String, owner_path: String, owner_kind: RoutineOwnerInputKind, routine_id: String)
          -> RoutineManualDispatchResult, AppError; Space, Create; |p| routine_space!(p);
    }
}
