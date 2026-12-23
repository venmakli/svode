export type RoutineOwnerKind = "registered_space" | "collection_directory";
export type RoutineResolvedOwnerKind = "project" | "space" | "collection";

export type RoutineTriggerType = "manual" | "schedule" | "event";
export type RoutineActionType = "run_agent" | "update_properties";
export type RoutineEventType =
  | "collection.entry_created"
  | "collection.field_changed"
  | "collection.entry_deleted";

export type RoutineTimeBasis =
  | { mode: "local" }
  | { mode: "fixed"; timezone: string };

export type RoutineTrigger =
  | { type: "manual" }
  | {
      type: "schedule";
      cron: string;
      timeBasis: RoutineTimeBasis;
      missedRuns: "skip" | "run_once";
    }
  | {
      type: "event";
      event: RoutineEventType;
      match?: {
        field: string;
        from?: unknown;
        to?: unknown;
      } | null;
    };

export type RoutineAction =
  | {
      type: "run_agent";
      executor: string;
    }
  | {
      type: "update_properties";
      target: "trigger.entry";
      set: Readonly<Record<string, unknown>>;
    };

export interface RoutineDefinition {
  name: string;
  description: string;
  enabled: boolean | null;
  trigger: RoutineTrigger;
  action: RoutineAction;
  body: string;
}

export interface RoutineDiagnostic {
  code: string;
  message: string;
  field: string | null;
  path: string | null;
}

export interface RoutineNameConflictProjection {
  conflictingPaths: readonly string[];
}

export interface RoutineNameConflictEvidence {
  routineId: string | null;
  name: string;
  filename: string;
  path: string;
}

export interface RoutineNameConflict {
  resolvedOwnerKind: RoutineResolvedOwnerKind;
  spaceId: string;
  ownerPath: string;
  conflicts: readonly RoutineNameConflictEvidence[];
}

export interface RoutineItem {
  id: string;
  routineId: string | null;
  definitionPath: string;
  filename: string;
  fingerprint: string;
  name: string;
  nameConflict?: RoutineNameConflictProjection | null;
  description: string;
  definition: RoutineDefinition | null;
  diagnostics: readonly RoutineDiagnostic[];
  valid: boolean;
  lastRunAt: string | null;
  lastRunOrigin: "local" | "remote" | null;
  nextRunAt: string | null;
  lastRun: RoutineRunRef | null;
}

export interface RoutineRunRef {
  routineRunId: string;
  launchId: string;
  agentSessionId: string;
  sourceSessionId: string | null;
  awaitingOutcome?: boolean;
  failure?: "agent" | "action" | "dispatch" | "unknown" | null;
  active: boolean;
  /** The run's launch was refused before its first prompt. */
  refusal: RoutineLaunchRefusal | null;
}

export type RoutineLaunchRefusalReason =
  | "default_agent_not_set"
  | "unknown_agent"
  | "mode_unavailable"
  | "agent_not_ready"
  | "connection_failed"
  | "setting_not_declared"
  | "setting_is_mode"
  | "setting_refused";

/**
 * Why a launch of an Agent Actor was refused before its first prompt, with
 * where it is fixed: the Actor's binding or the agent settings.
 */
export interface RoutineLaunchRefusal {
  reason: RoutineLaunchRefusalReason;
  recovery: "actor_editor" | "agent_settings";
  agent: string | null;
  setting: string | null;
  value: string | null;
  detail: string | null;
}

export interface RoutineSessionTarget {
  sessionId: string;
  launchId: string;
  routine?: {
    projectPath: string;
    routineRunId: string;
    spaceId: string;
    ownerPath: string;
    ownerKind: RoutineOwnerKind;
  };
}

/**
 * Where the Routines of one owner belong, by name, not by folder or path:
 * the place of their definition files, so nothing is written when a name
 * changes.
 */
export interface RoutineOwnership {
  /** The project root, the Space itself or the Space of the Collection. */
  space: string | null;
  /** The owning Collection; null for Routines of the project or a Space. */
  collection: string | null;
}

export type RoutineDispatchBlockedCode =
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

export type RoutineManualDispatchResult =
  | {
      status: "started" | "focused";
      routineId: string;
      routineRunId: string;
      launchId: string;
      agentSessionId: string;
      sourceSessionId: string | null;
    }
  | {
      status: "blocked";
      routineId: string;
      code: RoutineDispatchBlockedCode;
      previousRunId?: string;
      message: string;
      refusal: RoutineLaunchRefusal | null;
    }
  | {
      status: "failed";
      routineId: string;
      routineRunId: string;
      launchId: string;
      agentSessionId: string;
      message: string;
      refusal: RoutineLaunchRefusal | null;
    };

/** An Agent Actor of the Space a Routine launches in. */
export interface RoutineAgentActorTarget {
  spaceId: string;
  actorId: string;
}

/** Where a refused launch is fixed, offered by the host of the Routines. */
export interface RoutineLaunchRecoveryActions {
  /** Opens the Agent Actor of the Routine in its editor. */
  onOpenAgentActor?(actorId: string): void;
  onOpenAgentSettings?(): void;
}

export interface RoutineCatalogSnapshot {
  catalogFingerprint: string;
  refreshedAt: string;
  resolvedOwnerKind: RoutineResolvedOwnerKind;
  spaceId: string;
  ownerPath: string;
  items: readonly RoutineItem[];
  diagnostics: readonly RoutineDiagnostic[];
}

export type RoutineCatalogState =
  | { phase: "initial" }
  | {
      phase: "blocking_error";
      error: string;
      retrying: boolean;
    }
  | {
      phase: "ready";
      snapshot: RoutineCatalogSnapshot;
      refreshing: boolean;
      refreshError: string | null;
    };

export type RoutineMutationResult =
  | {
      status: "applied";
      snapshot: RoutineCatalogSnapshot;
      routineId: string;
      changedPaths: readonly string[];
      warnings: readonly RoutineDiagnostic[];
    }
  | { status: "stale"; currentFingerprint: string | null }
  | { status: "name_conflict"; conflict: RoutineNameConflict }
  | { status: "blocked"; message: string };

/** Why a run's agent was launched in its terminal instead of the chat. */
export type RoutineTerminalChoice =
  | "chat_unavailable"
  | "binding_not_acp"
  | "acp_failed_before_prompt";

/** How a run's agent was launched (Stage 10 `02`, Routine launch through ACP). */
export type RoutineRunLaunch =
  | { transport: "acp" }
  | {
      transport: "terminal";
      /** Null for a run launched before the chat existed. */
      reason: RoutineTerminalChoice | null;
      /** The agent's or connection's own text behind the reason. */
      detail: string | null;
    };

/**
 * A session whose Routine is resolved: by the launch id it carries or, for
 * an ACP launch, by its catalog id.
 */
export interface RoutineLaunchSession {
  id: string;
  launchId?: string | null;
}

/** The Routine that launched a session, resolved by its launch identity. */
export interface RoutineLaunchLink {
  launchId: string;
  /** The catalog id the run recorded for its session. */
  agentSessionId: string;
  launch: RoutineRunLaunch;
  routineId: string;
  resolvedOwnerKind: RoutineResolvedOwnerKind;
  /** Registered Space of the owner; `null` for the project root. */
  spaceId: string | null;
  ownerPath: string;
  /** Current name, or the last known one once the definition is gone. */
  name: string;
  definitionPresent: boolean;
}
