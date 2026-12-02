pub mod host;
use svode_core::routines::model::{
    RoutineCatalogSnapshot, RoutineDefinition, RoutineMutationResult, RoutineOwnerInputKind,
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
    capability RoutineDefinitions;
    trait RoutineOperations {
        List => routines_list(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind)
          -> RoutineCatalogSnapshot, AppError; Space, Read; |p| routine_space!(p);
          @channel ["projectPath" => project_path, "spacePath" => space_path];
        Refresh => routines_refresh(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind)
          -> RoutineCatalogSnapshot, AppError; Space, Read; |p| routine_space!(p);
          @channel ["projectPath" => project_path, "spacePath" => space_path];
        Create => routines_create(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind, definition: RoutineDefinition)
          -> RoutineMutationResult, AppError; Space, Create; |p| routine_space!(p);
          @channel ["projectPath" => project_path, "spacePath" => space_path];
        Update => routines_update(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind, routine_id: String,
          expected_fingerprint: String, materialize_filename: bool, definition: RoutineDefinition)
          -> RoutineMutationResult, AppError; Space, Change; |p| routine_space!(p);
          @channel ["projectPath" => project_path, "spacePath" => space_path];
        Delete => routines_delete(project_path: String, space_path: String, space_id: String,
          owner_path: String, owner_kind: RoutineOwnerInputKind, routine_id: String,
          expected_fingerprint: String)
          -> RoutineMutationResult, AppError; Space, Change; |p| routine_space!(p);
          @channel ["projectPath" => project_path, "spacePath" => space_path];
    }
}
