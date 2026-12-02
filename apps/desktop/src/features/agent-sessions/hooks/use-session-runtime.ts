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
  const { status } = useProjectConnection(remote ? projectPath : null);
  const connected = !remote || projectRuntimeAvailable(status);
  const supported = !remote || !connected || status?.capabilities?.includes("agent_sessions") !== false;
  return { remote, connected, supported, available: connected && supported };
}
