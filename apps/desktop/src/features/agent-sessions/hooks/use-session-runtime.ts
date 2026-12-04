import {
  projectRuntimeAvailable,
  useProjectConnection,
} from "@/features/runtime-connection/connection";
import { useSpace } from "@/features/space";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";

/** The project window is bound to the session machine; there is no local fallback. */
export function useSessionRuntime() {
  const projectPath = useSpace((state) => state.activeRootPath);
  const remote = isRemoteCopyKey(projectPath);
  const {
    status,
    pending: awaitingSnapshot,
    epoch,
  } = useProjectConnection(remote ? projectPath : null);
  const online = projectRuntimeAvailable(status);
  const connected = !remote || (online && Array.isArray(status?.capabilities));
  const pending =
    remote &&
    (awaitingSnapshot ||
      (online && !connected) ||
      status?.phase === "connecting" ||
      status?.phase === "reconnecting");
  const supported =
    !remote ||
    (status?.phase !== "missingCapability" &&
      (!connected ||
        status?.capabilities?.includes("agent_sessions") === true));
  // Reading the host's agent offers/default is a separate capability from
  // opening an existing session.
  const deviceAgentsSupported =
    !remote ||
    !connected ||
    status?.capabilities?.includes("device_agents") === true;
  return {
    remote,
    connected,
    supported,
    deviceAgentsSupported,
    terminalsSupported:
      !remote ||
      (connected && status?.capabilities?.includes("terminals") === true),
    pending,
    phase: status?.phase,
    epoch,
    available: connected && supported,
  };
}
