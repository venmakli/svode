import { invokeCommand } from "@/platform/native/invoke";
import { getActiveCopySession } from "./copy-address";

export type ProjectConnectionPhase =
  | "connecting"
  | "connected"
  | "reconnecting"
  | "restarted"
  | "rejected"
  | "needsLogin"
  | "hostUnavailable"
  | "runtimeStopped"
  | "machineChanged"
  | "projectUnavailable"
  | "missingCapability"
  | "updateHost"
  | "updateClient";

export interface ProjectConnectionStatus {
  phase: ProjectConnectionPhase;
  machineName: string | null;
  diagnostic?: string | null;
  capabilities?: string[];
}

export function readProjectConnection(projectPath: string) {
  return invokeCommand<ProjectConnectionStatus | null>("runtime_request", {
    copySession: getActiveCopySession(),
    request: { type: "project_connection_status", projectPath },
  });
}

export function retryProjectConnection(projectPath: string) {
  return invokeCommand<void>("runtime_request", {
    copySession: getActiveCopySession(),
    request: { type: "retry_project_connection", projectPath },
  });
}
