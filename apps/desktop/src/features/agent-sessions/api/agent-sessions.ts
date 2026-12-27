import {
  holdAgentSessionCatalog as holdAgentSessionCatalogCommand,
  hotStatusAgentSessions as hotStatusAgentSessionsCommand,
  getLinkedSessionSource,
  listAgentSessions as listAgentSessionsCommand,
  listSavedAgentSessions as listSavedAgentSessionsCommand,
  raiseAgentSessionCatalog as raiseAgentSessionCatalogCommand,
  reenterAgentSession as reenterAgentSessionCommand,
  refreshAgentSessions as refreshAgentSessionsCommand,
  releaseAgentSessionCatalog,
} from "@/platform/agent-sessions/agent-sessions-api";
import {
  listProjectOpeners,
  openSessionDirectoryInApp,
  type ExternalAppDto,
} from "@/platform/project-openers";

import type { RoutineCatalogTarget, TerminalAttempt } from "@/platform/agent-sessions/agent-sessions-api";

export type { RoutineCatalogScope, RoutineCatalogTarget, TerminalAttempt } from "@/platform/agent-sessions/agent-sessions-api";

export type {
  AgentResumeCommand,
  AgentSession,
  AgentSessionCapabilities,
  AgentSessionReentryError,
  AgentSessionReentryErrorCode,
  AgentSessionReentryMode,
  AgentSessionReentryResult,
  AgentSessionsHotStatusResult,
  AgentSessionsListResult,
  AgentSessionsListStatus,
  LinkedSessionSourceView,
  AgentSessionSource,
  AgentSessionSourceReport,
  AgentSessionStatus,
} from "@/platform/agent-sessions/agent-sessions-api";

export { getLinkedSessionSource };

export function listAgentSessions(projectPath: string, terminalAttempt?: TerminalAttempt) {
  return listAgentSessionsCommand(projectPath, terminalAttempt);
}

export function listSavedAgentSessions(projectPath: string) {
  return listSavedAgentSessionsCommand(projectPath);
}

export function refreshAgentSessions(
  projectPath: string,
  routineTarget?: RoutineCatalogTarget,
  terminalAttempt?: TerminalAttempt,
) {
  return refreshAgentSessionsCommand(projectPath, routineTarget, terminalAttempt);
}

export function raiseAgentSessionCatalog(lease?: string) {
  return raiseAgentSessionCatalogCommand(lease);
}

/**
 * Keeps the catalogue connections of an open Sessions collection; the
 * returned release ends the hold, also when it is still being granted.
 */
export function holdAgentSessionCatalog(lease?: string): () => void {
  const hold = holdAgentSessionCatalogCommand(lease);
  hold.catch((error: unknown) => {
    console.error("Failed to hold the session catalogue:", error);
  });
  return () => {
    void hold
      .then((id) => releaseAgentSessionCatalog(id, lease))
      .catch(() => {});
  };
}

export function hotStatusAgentSessions(
  projectPath: string,
  sessionIds: string[],
  lease?: string,
) {
  return hotStatusAgentSessionsCommand(projectPath, sessionIds, lease);
}

export function reenterAgentSession(
  projectPath: string,
  sessionId: string,
  lease?: string,
) {
  return reenterAgentSessionCommand(projectPath, sessionId, lease);
}

const EXTERNAL_TERMINAL_APP_ID = "terminal";

/** Opens a session cwd in an installed terminal, the system one by default. */
export function openSessionCwdInExternalTerminal(
  cwd: string,
  session: { id: string; projectPath?: string },
  appId: string = EXTERNAL_TERMINAL_APP_ID,
) {
  return openSessionDirectoryInApp(cwd, appId, session.projectPath, session.id);
}

/** The installed terminals of the external application catalog. */
export async function listExternalTerminalApps(): Promise<ExternalAppDto[]> {
  const apps = await listProjectOpeners();
  return apps.filter((app) => app.kind === "terminal");
}

/** The installed terminal that opens a session cwd, when available. */
export async function loadExternalTerminalApp(): Promise<ExternalAppDto | null> {
  const apps = await listProjectOpeners();
  return apps.find((app) => app.id === EXTERNAL_TERMINAL_APP_ID) ?? null;
}
