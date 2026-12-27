pub mod host;
use svode_core::routines::model::{
    RoutineCatalogSnapshot, RoutineDefinition, RoutineMutationResult, RoutineOwnerInputKind,
};

use crate::{error::AppError, registry::operations};

operations! {
    routes svode_protocol::routing::operations;
    trait RoutineOperations {
        List => routines_list(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind)
          -> RoutineCatalogSnapshot, AppError;
        Refresh => routines_refresh(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind)
          -> RoutineCatalogSnapshot, AppError;
        Create => routines_create(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind, definition: RoutineDefinition)
          -> RoutineMutationResult, AppError;
        Update => routines_update(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind, routine_id: String,
          expected_fingerprint: String, materialize_filename: bool, definition: RoutineDefinition)
          -> RoutineMutationResult, AppError;
        Delete => routines_delete(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind, routine_id: String,
          expected_fingerprint: String)
          -> RoutineMutationResult, AppError;
    }
}
