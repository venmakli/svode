import { invokeRuntime } from "@/platform/runtime/client";
import { listenScopedSignal } from "@/platform/runtime/signals";

export type RepositoryAccessStatusDto =
  | "local"
  | "checking"
  | "writable"
  | "read_only"
  | "unknown";

export type RepositoryAccessReasonDto =
  | "not_checked"
  | "auth_required"
  | "offline_or_timeout"
  | "unsupported_ref"
  | "unsupported_remote_configuration"
  | "ambiguous_rejection"
  | "lease_conflict"
  | "expired"
  | "remote_changed";

export interface RepositoryAccessSnapshotDto {
  repositoryId: string;
  generation: number;
  status: RepositoryAccessStatusDto;
  reason?: RepositoryAccessReasonDto;
  checkedAt?: number;
  expiresAt?: number;
  lastKnownStatus?: RepositoryAccessStatusDto;
}

export interface RepositoryAccessChangedEventDto {
  repositoryId: string;
}

export type RepositoryAccessDeniedReasonDto =
  | RepositoryAccessReasonDto
  | "mutation_plan_changed"
  | "none";

export interface RepositoryAccessBlockerDto {
  repositoryId: string;
  repositoryPath: string;
  status: RepositoryAccessStatusDto;
  reason: RepositoryAccessDeniedReasonDto;
}

export interface RepositoryAccessDeniedDto {
  kind: "repository_access_denied";
  repositoryId: string;
  status: RepositoryAccessStatusDto;
  reason: RepositoryAccessDeniedReasonDto;
  blockers: RepositoryAccessBlockerDto[];
}

export function activateRepositoryAccess(
  spacePath: string,
): Promise<RepositoryAccessSnapshotDto> {
  return invokeRuntime<RepositoryAccessSnapshotDto>(
    "repository_access_activate",
    { spacePath },
  );
}

export function getRepositoryAccess(
  spacePath: string,
): Promise<RepositoryAccessSnapshotDto> {
  return invokeRuntime<RepositoryAccessSnapshotDto>("repository_access_get", {
    spacePath,
  });
}

export function verifyRepositoryAccess(
  spacePath: string,
): Promise<RepositoryAccessSnapshotDto> {
  return invokeRuntime<RepositoryAccessSnapshotDto>(
    "repository_access_verify",
    { spacePath },
  );
}

export function listenRepositoryAccessChanged(
  handler: (event: { payload: RepositoryAccessChangedEventDto }) => void,
  onRefresh: (paths: string[]) => void,
): Promise<() => void> {
  return listenScopedSignal({ kind: "host" }, (signal) => {
    if (signal.name === "git:repository-access-changed")
      handler({ payload: signal.payload });
    else if (signal.name === "runtime:refresh")
      onRefresh([signal.payload.projectPath, ...signal.payload.spaces]);
  });
}

export function toRepositoryAccessDeniedDto(
  error: unknown,
): RepositoryAccessDeniedDto | null {
  const candidate = unwrapCause(error);
  if (!isRecord(candidate)) return null;
  if (candidate.kind !== "repository_access_denied") return null;
  if (typeof candidate.repositoryId !== "string") return null;
  if (!isRepositoryAccessStatus(candidate.status)) return null;
  if (!isRepositoryAccessDeniedReason(candidate.reason)) return null;
  return {
    kind: "repository_access_denied",
    repositoryId: candidate.repositoryId,
    status: candidate.status,
    reason: candidate.reason,
    blockers: Array.isArray(candidate.blockers)
      ? candidate.blockers.flatMap((blocker) => {
          const dto = toRepositoryAccessBlockerDto(blocker);
          return dto ? [dto] : [];
        })
      : [],
  };
}

function toRepositoryAccessBlockerDto(
  value: unknown,
): RepositoryAccessBlockerDto | null {
  if (!isRecord(value)) return null;
  if (typeof value.repositoryId !== "string") return null;
  if (typeof value.repositoryPath !== "string" || !value.repositoryPath)
    return null;
  if (!isRepositoryAccessStatus(value.status)) return null;
  if (!isRepositoryAccessDeniedReason(value.reason)) return null;
  return {
    repositoryId: value.repositoryId,
    repositoryPath: value.repositoryPath,
    status: value.status,
    reason: value.reason,
  };
}

function unwrapCause(error: unknown): unknown {
  if (isRecord(error) && "cause" in error && error.cause != null) {
    return error.cause;
  }
  return error;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function isRepositoryAccessStatus(
  value: unknown,
): value is RepositoryAccessStatusDto {
  return (
    value === "local" ||
    value === "checking" ||
    value === "writable" ||
    value === "read_only" ||
    value === "unknown"
  );
}

function isRepositoryAccessDeniedReason(
  value: unknown,
): value is RepositoryAccessDeniedReasonDto {
  return (
    value === "not_checked" ||
    value === "auth_required" ||
    value === "offline_or_timeout" ||
    value === "unsupported_ref" ||
    value === "unsupported_remote_configuration" ||
    value === "ambiguous_rejection" ||
    value === "lease_conflict" ||
    value === "expired" ||
    value === "remote_changed" ||
    value === "mutation_plan_changed" ||
    value === "none"
  );
}
