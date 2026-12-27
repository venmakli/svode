import type { CopyAddress } from "./copy-address";
import type { RuntimeClient } from "./transport";
export type ProjectConnectionPhase =
  | "connecting"
  | "connected"
  | "reconnecting"
  | "restarted"
  | "rejected"
  | "needsLogin"
  | "hostUnavailable"
  | "runtimeStopped"
  | "stopping"
  | "disconnected"
  | "machineRemoved"
  | "machineChanged"
  | "projectUnavailable"
  | "missingCapability"
  | "updateHost"
  | "updateClient";

export interface ProjectConnectionStatus {
  phase: ProjectConnectionPhase;
  machineName: string | null;
  machineId?: string;
  diagnostic?: string | null;
  capabilities?: string[];
}

export function createConnection(client: RuntimeClient, copy: CopyAddress) {
  async function readProjectConnection(projectPath: string) {
    const copySession = copy.getActiveCopySession();
    const status = await client.request<ProjectConnectionStatus | null>(
      { type: "project_connection_status", projectPath },
      { copySession },
    );
    return copySession === copy.getActiveCopySession() ? status : null;
  }

  function retryProjectConnection(projectPath: string) {
    return client.request<void>(
      { type: "retry_project_connection", projectPath },
      { copySession: copy.getActiveCopySession() },
    );
  }

  function disconnectProjectConnection(projectPath: string) {
    return client.request<void>(
      { type: "disconnect_project_connection", projectPath },
      { copySession: copy.getActiveCopySession() },
    );
  }

  return {
    readProjectConnection,
    retryProjectConnection,
    disconnectProjectConnection,
  };
}
