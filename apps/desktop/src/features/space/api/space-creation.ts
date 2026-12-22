import * as m from "@/paraglide/messages.js";
import { confirmRuntimeCreation } from "@/features/runtime-connection/recovery";

export function confirmSpaceCreation<T>(
  creation: Promise<T>,
  afterLateConfirmation?: (value: T) => Promise<void>,
): Promise<T> {
  return confirmRuntimeCreation(creation, {
    checking: m.space_creation_checking(),
    confirmed: m.space_creation_confirmed(),
    refused: () => m.space_creation_refused(),
    afterLateConfirmation,
  });
}

export function spaceCreationProblem(error: unknown): string {
  if (!error || typeof error !== "object" || !("kind" in error)) {
    return m.space_create_unknown();
  }
  switch (error.kind) {
    case "file_already_exists":
      return m.space_create_folder();
    case "repository_access_denied":
    case "path_not_accessible":
      return m.space_create_access();
    case "io":
      return m.space_create_io();
    case "git_command_failed":
    case "git_not_found":
    case "git_unsupported":
      return m.space_create_git();
    case "general": {
      // Legacy general errors have no finer code. Never display their payload.
      const message = "message" in error ? error.message : null;
      if (
        typeof message === "string" &&
        message.startsWith("Protected project topology:")
      ) {
        return m.space_create_topology();
      }
      if (
        message === "A submodule space needs a Project with a Git repository"
      ) {
        return m.space_create_submodule();
      }
    }
  }
  return m.space_create_unknown();
}
