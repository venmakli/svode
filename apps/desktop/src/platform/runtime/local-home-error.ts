import * as m from "@/paraglide/messages.js";

export type LocalFailure =
  | "legacy_migration_required"
  | "first_open_incomplete"
  | "downgrade_refused"
  | "install_source_unverified"
  | "startup_timeout"
  | "startup_exited"
  | "startup_unknown"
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

function lastStartupStage(stage: unknown) {
  switch (stage) {
    case "launch":
      return m.local_startup_launch();
    case "manager":
      return m.local_startup_manager();
    case "submitted":
      return m.local_startup_submitted();
    case "channel":
      return m.local_startup_channel();
    case "authenticated":
      return m.local_startup_authenticated();
    default:
      return m.local_startup_process();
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
          evidence?: {
            message?: unknown;
            stage?: unknown;
            elapsedMs?: unknown;
            exitCode?: unknown;
          } | null;
        };
      };
    }
  ).evidence?.failure;
  if (failure?.class === "operation") {
    const { message, stage, elapsedMs, exitCode } = failure.evidence ?? {};
    const diagnostic =
      typeof elapsedMs === "number" && typeof stage === "string"
        ? [
            lastStartupStage(stage),
            m.local_startup_elapsed({ ms: String(elapsedMs) }),
            typeof exitCode === "number" &&
              m.local_startup_exit_code({ code: String(exitCode) }),
            failure.code,
          ]
            .filter(Boolean)
            .join("\n")
        : typeof message === "string"
          ? message
          : failure.code;
    const problem = (state: LocalFailure, text: string) =>
      new LocalHomeConnectionError(text, state, diagnostic);
    switch (failure.code) {
      case "LOCAL_STARTUP_TIMEOUT":
        return problem("startup_timeout", m.local_startup_timeout_help());
      case "LOCAL_STARTUP_EXITED":
        return problem("startup_exited", m.local_startup_exited_help());
      case "LOCAL_STARTUP_DISCONNECTED":
        return problem(
          "startup_unknown",
          m.local_startup_unknown_help({
            stage: lastStartupStage(stage),
          }),
        );
      case "LOCAL_STARTUP_LAUNCH_FAILED":
        return problem("recovery_failed", m.local_startup_launch_failed());
      case "LOCAL_STARTUP_MANAGER_FAILED":
        return problem("recovery_failed", m.local_startup_manager_failed());
      case "LOCAL_STARTUP_REFUSED":
        return problem("recovery_failed", m.local_startup_refused());
      case "LOCAL_STARTUP_OWNER_UNVERIFIED":
        return problem("unavailable", m.local_startup_owner());
      case "LOCAL_STARTUP_INSTALLATION":
        return problem("recovery_failed", m.local_startup_installation());
      case "LOCAL_STARTUP_UPDATE_HOST":
        return problem("unavailable", m.local_startup_update_host());
      case "LOCAL_STARTUP_UPDATE_CLIENT":
        return problem("unavailable", m.runtime_connection_update_client());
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
