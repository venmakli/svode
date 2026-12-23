import { invokeRuntime } from "@/platform/runtime/client";
import {
  listenScopedSignal,
  type RoutineInvalidationSignal,
  type SignalScope,
} from "@/platform/runtime/signals";

export type RoutineOwnerKindDto = "registered_space" | "collection_directory";
export type RoutineResolvedOwnerKindDto = RoutineInvalidationSignal["ownerKind"];
export type RoutineTriggerTypeDto = "manual" | "schedule" | "event";
export type RoutineActionTypeDto = "run_agent" | "update_properties";
export type RoutineEventTypeDto =
  | "collection.entry_created"
  | "collection.field_changed"
  | "collection.entry_deleted";

export type RoutineTimeBasisDto =
  | { mode: "local" }
  | { mode: "fixed"; timezone: string };

export type RoutineTriggerDto =
  | { type: "manual" }
  | {
      type: "schedule";
      cron: string;
      timeBasis: RoutineTimeBasisDto;
      missedRuns: "skip" | "run_once";
    }
  | {
      type: "event";
      event: RoutineEventTypeDto;
      match?: {
        field: string;
        from?: unknown;
        to?: unknown;
      } | null;
    };

export type RoutineActionDto =
  | { type: "run_agent"; executor: string }
  | {
      type: "update_properties";
      target: "trigger.entry";
      set: Record<string, unknown>;
    };

export interface RoutineDefinitionDto {
  name?: string | null;
  description?: string | null;
  enabled?: boolean | null;
  trigger: RoutineTriggerDto;
  action: RoutineActionDto;
  body: string;
}

export interface RoutineDiagnosticDto {
  code: string;
  message: string;
  field?: string | null;
  path?: string | null;
}

export interface RoutineNameConflictProjectionDto {
  conflictingPaths: string[];
}

export interface RoutineNameConflictEvidenceDto {
  routineId: string | null;
  name: string;
  filename: string;
  path: string;
}

export interface RoutineNameConflictDto {
  owner: {
    kind: RoutineResolvedOwnerKindDto;
    spaceId: string;
    ownerPath: string;
  };
  conflicts: RoutineNameConflictEvidenceDto[];
}

export interface RoutineItemDto {
  routineId: string | null;
  filename: string;
  path: string;
  name: string;
  nameConflict?: RoutineNameConflictProjectionDto | null;
  description: string | null;
  enabled: boolean | null;
  triggerType: RoutineTriggerTypeDto | null;
  triggerSummary: string | null;
  actionType: RoutineActionTypeDto | null;
  actionSummary: string | null;
  executor: string | null;
  lastRunAt: string | null;
  lastRunOrigin?: "local" | "remote" | null;
  nextRunAt: string | null;
  lastRun?: RoutineRunRefDto | null;
  fingerprint: string;
  executionFingerprint: string;
  definition: RoutineDefinitionDto | null;
  diagnostics: RoutineDiagnosticDto[];
}

export interface RoutineRunRefDto {
  routineRunId: string;
  launchId: string;
  agentSessionId: string;
  sourceSessionId?: string | null;
  awaitingOutcome?: boolean;
  failure?: "agent" | "action" | "dispatch" | "unknown" | null;
  active: boolean;
  refusal?: RoutineLaunchRefusalDto | null;
}

/** Why a launch of an Agent Actor was refused before its first prompt. */
export interface RoutineLaunchRefusalDto {
  reason:
    | "default_agent_not_set"
    | "unknown_agent"
    | "mode_unavailable"
    | "agent_not_ready"
    | "connection_failed"
    | "setting_not_declared"
    | "setting_is_mode"
    | "setting_refused";
  recovery: "actor_editor" | "agent_settings";
  agent?: string | null;
  setting?: string | null;
  value?: string | null;
  detail?: string | null;
}

export interface RoutineCatalogSnapshotDto {
  owner: {
    kind: RoutineResolvedOwnerKindDto;
    spaceId: string;
    ownerPath: string;
  };
  routines: RoutineItemDto[];
  diagnostics: RoutineDiagnosticDto[];
  catalogFingerprint: string;
  refreshedAt: string;
}

export interface RoutineAutomaticConsentDto {
  enabled: boolean;
  storageResetPending: boolean;
}

export type RoutineInvalidatedEventDto = RoutineInvalidationSignal;

export type RoutineMutationResultDto =
  | {
      status: "applied";
      routineId: string;
      snapshot: RoutineCatalogSnapshotDto;
      changedPaths: string[];
      warnings: RoutineDiagnosticDto[];
    }
  | { status: "stale"; currentFingerprint?: string | null }
  | { status: "name_conflict"; conflict: RoutineNameConflictDto }
  | { status: "blocked"; message: string };

export type RoutineDispatchBlockedCodeDto =
  | "confirmation_required"
  | "fingerprint_conflict"
  | "invalid_routine"
  | "non_manual_trigger"
  | "unsupported_action"
  | "missing_executor"
  | "missing_actor_id"
  | "ambiguous_actor_id"
  | "unavailable_executor"
  | "repository_access_denied";

export type RoutineManualDispatchResultDto =
  | {
      status: "started" | "focused";
      routineId: string;
      routineRunId: string;
      launchId: string;
      agentSessionId: string;
      sourceSessionId?: string | null;
    }
  | {
      status: "blocked";
      routineId: string;
      code: RoutineDispatchBlockedCodeDto;
      previousRunId?: string;
      message: string;
      refusal?: RoutineLaunchRefusalDto | null;
    }
  | {
      status: "failed";
      routineId: string;
      routineRunId: string;
      launchId: string;
      agentSessionId: string;
      message: string;
      refusal?: RoutineLaunchRefusalDto | null;
    };

interface RoutineOwnerCommandInput {
  projectPath: string;
  spacePath: string;
  spaceId: string;
  ownerPath: string;
  ownerKind: RoutineOwnerKindDto;
}

export function listRoutines(input: RoutineOwnerCommandInput) {
  return invokeRuntime<RoutineCatalogSnapshotDto>("routines_list", {
    ...input,
  });
}

export function refreshRoutines(input: RoutineOwnerCommandInput) {
  return invokeRuntime<RoutineCatalogSnapshotDto>("routines_refresh", {
    ...input,
  });
}

export type RoutineTerminalChoiceDto =
  | "chat_unavailable"
  | "binding_not_acp"
  | "acp_failed_before_prompt";

export type RoutineRunLaunchDto =
  | { transport: "acp" }
  | {
      transport: "terminal";
      reason: RoutineTerminalChoiceDto | null;
      detail: string | null;
    };

export interface RoutineLaunchLinkDto {
  launchId: string;
  agentSessionId: string;
  launch: RoutineRunLaunchDto;
  routineId: string;
  ownerKind: RoutineResolvedOwnerKindDto;
  spaceId: string | null;
  ownerPath: string;
  name: string;
  definitionPresent: boolean;
}

export function resolveRoutineLaunches(input: {
  projectPath: string;
  launchIds: readonly string[];
  sessionIds: readonly string[];
}) {
  return invokeRuntime<RoutineLaunchLinkDto[]>("routines_resolve_launches", {
    ...input,
  });
}

export function listenRoutinesInvalidated(
  { projectPath, spacePath }: { projectPath: string; spacePath?: string },
  handler: (payload: RoutineInvalidatedEventDto) => void,
): Promise<() => void> {
  const scope: SignalScope = spacePath
    ? { kind: "space", project: projectPath, space: spacePath }
    : { kind: "project", project: projectPath };
  return listenScopedSignal(scope, (signal) => {
    if (signal.name !== "routines:invalidated") return;
    const { payload } = signal;
    if (payload.projectPath !== projectPath) return;
    if (spacePath && payload.spacePath !== spacePath) return;
    handler(payload);
  });
}

export function createRoutine(
  input: RoutineOwnerCommandInput & {
    definition: RoutineDefinitionDto;
  },
) {
  return invokeRuntime<RoutineMutationResultDto>("routines_create", {
    ...input,
  });
}

export function updateRoutine(
  input: RoutineOwnerCommandInput & {
    routineId: string;
    expectedFingerprint: string;
    definition: RoutineDefinitionDto;
    materializeFilename: boolean;
  },
) {
  return invokeRuntime<RoutineMutationResultDto>("routines_update", {
    ...input,
  });
}

export function deleteRoutine(
  input: RoutineOwnerCommandInput & {
    routineId: string;
    expectedFingerprint: string;
  },
) {
  return invokeRuntime<RoutineMutationResultDto>("routines_delete", {
    ...input,
  });
}

export function dispatchManualRoutine(
  input: RoutineOwnerCommandInput & {
    routineId: string;
    expectedFingerprint: string;
    confirmedPreviousRunId?: string;
  },
) {
  return invokeRuntime<RoutineManualDispatchResultDto>(
    "routines_dispatch_manual",
    { ...input },
  );
}

export function getRoutineAutomaticConsent(input: RoutineOwnerCommandInput) {
  return invokeRuntime<RoutineAutomaticConsentDto>(
    "routines_get_automatic_consent",
    { ...input },
  );
}

export function setRoutineAutomaticConsent(
  input: RoutineOwnerCommandInput & { enabled: boolean },
) {
  return invokeRuntime<RoutineAutomaticConsentDto>(
    "routines_set_automatic_consent",
    { ...input },
  );
}

export function acknowledgeRoutineStorageRecovery(spacePath: string) {
  return invokeRuntime<void>("routines_acknowledge_storage_recovery", {
    spacePath,
  });
}
