//! Routines' execution and authority (not enabled on a headless project until phase 4).
pub mod boot_witness;
pub mod dispatch_preflight;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) mod original_turn;
pub mod property_action;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) mod recovery;

use crate::{Address, RuntimeError, error::AppError, registry::operations};
use svode_core::routines::model::{
    RoutineAutomaticConsent, RoutineHistoryCursor, RoutineHistoryPage, RoutineLaunchLink,
    RoutineManualDispatchResult, RoutineOwnerInputKind,
};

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
    trait RoutineExecutionOperations {
        ResolveLaunches => routines_resolve_launches(project_path: String, launch_ids: Vec<String>,
          session_ids: Vec<String>)
          -> Vec<RoutineLaunchLink>, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        ReadHistory => routines_read_history(project_path: String, space_path: String,
          space_id: String, owner_path: String, owner_kind: RoutineOwnerInputKind, routine_id: String,
          cursor: Option<RoutineHistoryCursor>, limit: u32)
          -> RoutineHistoryPage, RuntimeError; Space, Read; |p| routine_space!(p);
          @channel ["projectPath" => project_path, "spacePath" => space_path];
          @call_context context;
        StopRun => routines_stop_run(project_path: String, routine_run_id: String)
          -> (), RuntimeError; Project, Change; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
          @call_context context;
        GetAutomaticConsent => routines_get_automatic_consent(project_path: String,
          space_path: String, space_id: String, owner_path: String, owner_kind: RoutineOwnerInputKind)
          -> RoutineAutomaticConsent, AppError; Space, Read; |p| routine_space!(p);
          @channel ["projectPath" => project_path, "spacePath" => space_path];
        SetAutomaticConsent => routines_set_automatic_consent(project_path: String,
          space_path: String, space_id: String, owner_path: String, owner_kind: RoutineOwnerInputKind,
          enabled: bool)
          -> RoutineAutomaticConsent, AppError; Space, Change; |p| routine_space!(p);
          @channel ["projectPath" => project_path, "spacePath" => space_path];
        AcknowledgeStorageRecovery => routines_acknowledge_storage_recovery(space_path: String)
          -> (), AppError; Space, Change;
          |p| Address::Space { space: &p.space_path, project: None };
          @channel ["spacePath" => space_path];
        DispatchManual => routines_dispatch_manual(project_path: String, space_path: String,
          space_id: String, owner_path: String, owner_kind: RoutineOwnerInputKind, routine_id: String,
          expected_fingerprint: Option<String>, supports_confirmation: Option<bool>, confirmed_previous_run_id: Option<String>)
          -> RoutineManualDispatchResult, RuntimeError; Space, Create; |p| routine_space!(p);
          @channel ["projectPath" => project_path, "spacePath" => space_path];
          @call_context context;
          @routine_outcome routines_manual_outcome_by_key;
    }
}
