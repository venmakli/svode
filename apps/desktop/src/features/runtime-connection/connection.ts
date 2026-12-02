import type { ProjectConnectionStatus } from "@/platform/runtime/connection";

export { useProjectConnection } from "./hooks/use-project-connection";

/** A restarted runtime has already passed admission and installed new interests. */
export function projectRuntimeAvailable(
  status: ProjectConnectionStatus | null,
) {
  return status?.phase === "connected" || status?.phase === "restarted";
}

export { connectionLabel, connectionReason } from "./model/status-label";
