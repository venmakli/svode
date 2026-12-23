import * as m from "@/paraglide/messages.js";

export type LocalFailure =
  | "legacy_migration_required"
  | "first_open_incomplete"
  | "downgrade_refused"
  | "install_source_unverified"
  | "recovery_failed"
  | "updating_restarting"
  | "update_waiting_incompatible"
  | "unavailable";

export class LocalHomeConnectionError extends Error {
  constructor(
    message: string,
    readonly state: LocalFailure = "unavailable",
    readonly diagnostic?: string,
  ) {
    super(message);
  }
}

export function localHomeError(
  error: unknown,
  request?: Record<string, unknown>,
): LocalHomeConnectionError | null {
  if (
    !error ||
    typeof error !== "object" ||
    !("class" in error) ||
    error.class !== "operation" ||
    !("code" in error) ||
    error.code !== "LOCAL_HOME_CONNECTION_UNAVAILABLE"
  )
    return null;
  const failure = (
    error as {
      evidence?: {
        failure?: {
          class?: string;
          update_host?: boolean;
          code?: string;
          evidence?: { message?: unknown } | null;
        };
      };
    }
  ).evidence?.failure;
  if (failure?.class === "operation") {
    const message = failure.evidence?.message;
    const diagnostic = typeof message === "string" ? message : failure.code;
    const problem = (state: LocalFailure, text: string) =>
      new LocalHomeConnectionError(text, state, diagnostic);
    switch (failure.code) {
      case "INSTALL_LEGACY_DESKTOP":
      case "LEGACY_MIGRATION_REQUIRED":
        return problem(
          "legacy_migration_required",
          m.local_runtime_migration_help(),
        );
      case "INSTALL_FIRST_OPEN_UNVERIFIED":
      case "FIRST_OPEN_INCOMPLETE":
        return problem(
          "first_open_incomplete",
          m.local_runtime_incomplete_help(),
        );
      case "INSTALL_DOWNGRADE":
        return problem("downgrade_refused", m.local_runtime_downgrade_help());
      case "INSTALL_IMAGE_CHANGED":
      case "INSTALL_SOURCE_UNVERIFIED":
        return problem(
          "install_source_unverified",
          m.local_runtime_unverified_help(),
        );
      case "UPDATE_WAITING_INCOMPATIBLE":
        return problem(
          "update_waiting_incompatible",
          m.local_runtime_waiting_help(),
        );
      case "UPDATING_RESTARTING":
      case "INSTALL_UPDATE_IN_PROGRESS":
        return problem(
          "updating_restarting",
          m.local_runtime_restart_timeout(),
        );
      case "project_startup_unverified":
        return problem("recovery_failed", m.runtime_error_project_not_ready());
      default:
        return problem("recovery_failed", m.local_runtime_recovery_help());
    }
  }
  if (
    failure?.class === "address_denied" &&
    (request?.operation === "list_projects" ||
      request?.type === "retry_local_home")
  ) {
    return new LocalHomeConnectionError(m.home_project_list_unverified());
  }
  return new LocalHomeConnectionError(
    failure?.class === "incompatible_runtime"
      ? failure.update_host
        ? m.runtime_connection_update_host()
        : m.runtime_connection_update_client()
      : failure?.class === "capability_unavailable"
        ? m.runtime_error_capability_unavailable()
        : failure?.class === "address_denied"
          ? m.runtime_connection_reject_reason()
          : m.runtime_error_connection_unavailable(),
  );
}
