import { invokeRuntime } from "@/platform/runtime/client";
import {
  listenScopedSignal,
  type AgentActorCatalogInvalidationSignal,
} from "@/platform/runtime/signals";

/** An agent id from the registry; a catalog may hold one this build does not know. */
export type AgentAdapterIdDto = string;

/** A value of one setting as the agent names the setting and the value. */
export interface AgentActorSettingValueDto {
  setting: string;
  value: string;
}

/** The one binding of an Actor: a concrete agent or the participant's agent. */
export type AgentActorBindingDto =
  | { agent: AgentAdapterIdDto; settings: AgentActorSettingValueDto[] }
  | { participant: true };

/** The device mode of an Actor, kept with the agent it was chosen for. */
export interface AgentActorModeDto {
  agent: AgentAdapterIdDto;
  setting: string;
  value: string;
}

export interface AgentActorDto {
  id: string;
  name: string;
  description?: string | null;
  binding: AgentActorBindingDto;
}

export interface AgentActorAgentLabelDto {
  id: AgentAdapterIdDto;
  displayName: string;
}

/** What happened to an Agent Actor catalog that cannot be read. */
export type AgentActorCatalogUnavailableReasonDto =
  | "newer_format"
  | "damaged"
  | "unreadable";

export interface AgentActorCatalogDiagnosticDto {
  ownerPath: string;
  code: string;
  /** Present on a `catalog_unavailable` diagnostic whose cause has a class. */
  reason?: AgentActorCatalogUnavailableReasonDto;
  message: string;
}

export interface AgentActorsReadResultDto {
  resolution: {
    actors: {
      actor: AgentActorDto;
      ownerPath: string;
      mode: AgentActorModeDto | null;
      /** The version a write of the Actor expects: its definition and mode. */
      version: string;
    }[];
    diagnostics: AgentActorCatalogDiagnosticDto[];
  };
  ownerFingerprints: Record<string, string>;
  bindableAgents: AgentActorAgentLabelDto[];
}

export interface AgentActorRoutineReferenceDto {
  routineId: string;
  path: string;
  title: string;
  ownerPath: string;
}

export interface AgentActorDeleteReferencePreviewDto {
  actorId: string;
  references: AgentActorRoutineReferenceDto[];
  diagnostics: {
    ownerPath: string;
    path?: string | null;
    code: string;
    message: string;
  }[];
}

export type AgentActorMutationInputDto =
  | {
      kind: "create" | "update";
      actor: AgentActorDto;
      mode: AgentActorModeDto | null;
    }
  | { kind: "delete"; actorId: string }
  /** The local-only change of an existing Actor's device mode. */
  | { kind: "set_mode"; actorId: string; mode: AgentActorModeDto | null };

export type AgentActorPersistenceOutcomeDto =
  | { status: "committed" | "clean" }
  | {
      status: "pending";
      reason:
        | "policy_off"
        | "target_dirty"
        | "index_staged"
        | "target_changed"
        | "index_interference";
    }
  | { status: "failed"; message: string };

export type AgentActorMutationResultDto =
  | {
      status: "applied";
      /** The version of the Actor after the write; null once it is deleted. */
      version: string | null;
      persistence: AgentActorPersistenceOutcomeDto;
      rootPointer?: AgentActorPersistenceOutcomeDto | null;
    }
  /** The Actor changed since it was read: nothing was written. */
  | { status: "stale" }
  | { status: "blocked"; message: string };

export interface AgentActorCatalogSaveReviewDto {
  ownerPath: string;
  repositoryId: string;
  catalogFingerprint: string;
  targetStateFingerprint: string;
  rootPointerFingerprint?: string | null;
}

export type AgentActorCatalogSaveReviewResultDto =
  | { status: "clean" }
  | {
      status: "ready";
      review: AgentActorCatalogSaveReviewDto;
      requiresConsent: boolean;
    }
  | { status: "blocked"; message: string };

export type AgentActorCatalogSaveResultDto =
  | {
      status: "saved";
      catalog: AgentActorPersistenceOutcomeDto;
      rootPointer?: AgentActorPersistenceOutcomeDto | null;
    }
  | { status: "stale" }
  | { status: "blocked"; message: string };

export function getAgentActors(projectPath: string, spacePath: string) {
  return invokeRuntime<AgentActorsReadResultDto>("agent_actors_get", {
    projectPath,
    spacePath,
    standalone: false,
  });
}

export function listenAgentActorCatalogInvalidated(
  projectPath: string,
  spacePath: string,
  handler: (payload: AgentActorCatalogInvalidationSignal) => void,
): Promise<() => void> {
  // A Space may inherit the project root's catalog.
  return listenScopedSignal(
    { kind: "project", project: projectPath },
    (signal) => {
      if (
        signal.name === "runtime:refresh" &&
        signal.payload.projectPath === projectPath
      ) {
        handler({ projectPath, ownerPath: projectPath });
        return;
      }
      if (signal.name !== "agent-actors:invalidated") return;
      const { payload } = signal;
      if (
        payload.projectPath === projectPath &&
        (payload.ownerPath === projectPath || payload.ownerPath === spacePath)
      ) {
        handler(payload);
      }
    },
  );
}

export function generateAgentActorId() {
  return invokeRuntime<string>("agent_actors_generate_id");
}

export function previewAgentActorDeleteReferences(
  projectPath: string,
  ownerPath: string,
  actorId: string,
) {
  return invokeRuntime<AgentActorDeleteReferencePreviewDto>(
    "agent_actors_preview_delete_references",
    { actorId, ownerPath, projectPath },
  );
}

/**
 * One write of one Actor, applied while the Actor is at `expectedVersion`,
 * the version it was read at (null for a new Actor), whatever else changed
 * in its catalog.
 */
export function mutateAgentActor(
  projectPath: string,
  ownerPath: string,
  expectedVersion: string | null,
  mutation: AgentActorMutationInputDto,
) {
  return invokeRuntime<AgentActorMutationResultDto>("agent_actors_mutate", {
    expectedVersion,
    mutation,
    ownerPath,
    projectPath,
  });
}

export function getAgentActorCatalogSaveReview(
  projectPath: string,
  ownerPath: string,
) {
  return invokeRuntime<AgentActorCatalogSaveReviewResultDto>(
    "agent_actors_get_catalog_save_review",
    { ownerPath, projectPath },
  );
}

export function saveAgentActorCatalog(
  projectPath: string,
  ownerPath: string,
  review: AgentActorCatalogSaveReviewDto,
) {
  return invokeRuntime<AgentActorCatalogSaveResultDto>(
    "agent_actors_save_catalog",
    { ownerPath, projectPath, review },
  );
}
