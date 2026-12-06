import { useSessionExecution } from "./session-execution-context";
import type { LinkedSessionSourceView } from "../api";
import {
  projectRuntimeAvailable,
  useProjectConnection,
} from "@/features/runtime-connection/connection";
import { useSpace } from "@/features/space";
import { isHostOwnedProject, isRemoteCopyKey } from "@/platform/runtime/copy-address";

/** Session views and drafts may use a linked source without moving artifacts. */
export function useSessionRuntime(source?: LinkedSessionSourceView) {
  const context = useSessionExecution();
  const linked = source ?? context;
  const projectPath = useSpace((state) => state.activeRootPath);
  const remote = isRemoteCopyKey(projectPath);
  const hostOwned = isHostOwnedProject(projectPath);
  const {
    status,
    pending: awaitingSnapshot,
    epoch,
  } = useProjectConnection(hostOwned ? projectPath : null);
  const online = projectRuntimeAvailable(status);
  const connected = !hostOwned || (online && Array.isArray(status?.capabilities));
  const pending =
    hostOwned &&
    (awaitingSnapshot ||
      (online && !connected) ||
      status?.phase === "connecting" ||
      status?.phase === "reconnecting");
  const supported =
    !hostOwned ||
    (status?.phase !== "missingCapability" &&
      (!connected ||
        status?.capabilities?.includes("agent_sessions") === true));
  // Reading the host's agent offers/default is a separate capability from
  // opening an existing session.
  const deviceAgentsSupported =
    !hostOwned ||
    !connected ||
    status?.capabilities?.includes("device_agents") === true;
  if (linked) {
    const available =
      linked.available &&
      Boolean(linked.lease) &&
      connected &&
      (linked.capabilities ?? []).includes("agent_sessions");
    const capabilities = linked.capabilities ?? [];
    return {
      remote: isRemoteCopyKey(linked.projectPath),
      connected: available,
      supported: capabilities.includes("agent_sessions"),
      deviceAgentsSupported: capabilities.includes("device_agents"),
      terminalsSupported: available && capabilities.includes("terminals"),
      pending: false,
      phase: available ? undefined : ("disconnected" as const),
      epoch,
      sourceEpoch: `${linked.instanceId ?? ""}:${linked.generation ?? 0}`,
      available,
    };
  }
  return {
    remote,
    connected,
    supported,
    deviceAgentsSupported,
    terminalsSupported:
      !hostOwned ||
      (connected && status?.capabilities?.includes("terminals") === true),
    pending,
    phase: status?.phase,
    epoch,
    sourceEpoch: undefined,
    available: connected && supported,
  };
}
